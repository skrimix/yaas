#include <dxgi.h>
#include <flutter/dart_project.h>
#include <flutter/flutter_view_controller.h>
#include <flutter_windows.h>
#include <io.h>
#include <stdio.h>
#include <windows.h>

#include <atomic>
#include <filesystem>
#include <fstream>
#include <iostream>
#include <optional>
#include <sstream>
#include <string>
#include <thread>
#include <utility>
#include <vector>

#include "flutter_window.h"
#include "startup_renderer.h"
#include "utils.h"

namespace {

using yaas::AppendToEngineLog;
using yaas::HasRendererCliPrefix;
using yaas::kStartupTimeoutSeconds;
using yaas::NextFallbackMode;
using yaas::ParseModeToken;
using yaas::ParseRendererCliArg;
using yaas::ReadModeFromDir;
using yaas::RenderMode;
using yaas::RenderModeId;
using yaas::SaveFallbackMode;

constexpr DWORD kStartupTimeoutMs =
    static_cast<DWORD>(kStartupTimeoutSeconds) * 1000;

const char* RenderModeLabel(RenderMode mode) {
  switch (mode) {
    case RenderMode::kImpeller:
      return "Impeller (ANGLE/D3D11)";
    case RenderMode::kSkia:
      return "Skia (D3D11 / auto WARP fallback)";
    case RenderMode::kSoftware:
      return "Skia (Low-power GPU)";
  }
  return "Impeller (ANGLE/D3D11)";
}

std::wstring GetEnvVarW(const wchar_t* name) {
  DWORD needed = ::GetEnvironmentVariableW(name, nullptr, 0);
  if (needed == 0) {
    return L"";
  }
  std::wstring value(needed - 1, L'\0');
  ::GetEnvironmentVariableW(name, value.data(), needed);
  return value;
}

std::wstring Utf16FromUtf8(const std::string& utf8) {
  if (utf8.empty()) {
    return L"";
  }
  int len = ::MultiByteToWideChar(
      CP_UTF8, 0, utf8.data(), static_cast<int>(utf8.size()), nullptr, 0);
  if (len <= 0) {
    return L"";
  }
  std::wstring wide(static_cast<size_t>(len), L'\0');
  ::MultiByteToWideChar(CP_UTF8, 0, utf8.data(), static_cast<int>(utf8.size()),
                        wide.data(), len);
  return wide;
}

std::filesystem::path GetExecutablePath() {
  std::wstring buf(MAX_PATH, L'\0');
  while (true) {
    DWORD copied =
        ::GetModuleFileNameW(nullptr, buf.data(), static_cast<DWORD>(buf.size()));
    if (copied == 0) {
      return {};
    }
    if (copied < buf.size() - 1) {
      buf.resize(copied);
      return std::filesystem::path(buf);
    }
    buf.resize(buf.size() * 2);
  }
}

std::filesystem::path ResolveAppDataDir(bool portable_mode) {
  std::filesystem::path exe = GetExecutablePath();
  if (portable_mode && !exe.empty()) {
    return exe.parent_path() / L"_portable_data";
  }
  std::wstring appdata = GetEnvVarW(L"APPDATA");
  if (!appdata.empty()) {
    return std::filesystem::path(appdata) / L"YAAS";
  }
  std::wstring local_appdata = GetEnvVarW(L"LOCALAPPDATA");
  if (!local_appdata.empty()) {
    return std::filesystem::path(local_appdata) / L"YAAS";
  }
  wchar_t temp_dir[MAX_PATH] = {};
  DWORD len = ::GetTempPathW(MAX_PATH, temp_dir);
  if (len > 0 && len < MAX_PATH) {
    return std::filesystem::path(std::wstring(temp_dir, len)) / L"YAAS";
  }
  return std::filesystem::path(L"YAAS");
}

bool HasValidStdStream() {
  for (DWORD id : {STD_OUTPUT_HANDLE, STD_ERROR_HANDLE}) {
    HANDLE h = ::GetStdHandle(id);
    if (h != nullptr && h != INVALID_HANDLE_VALUE &&
        ::GetFileType(h) != FILE_TYPE_UNKNOWN) {
      return true;
    }
  }
  return false;
}

std::string DescribeGraphicsAdapters(size_t* hardware_adapter_count_out) {
  if (hardware_adapter_count_out) {
    *hardware_adapter_count_out = 0;
  }
  IDXGIFactory1* factory = nullptr;
  if (FAILED(::CreateDXGIFactory1(IID_PPV_ARGS(&factory))) || !factory) {
    return "  (CreateDXGIFactory1 failed)\n";
  }

  std::ostringstream out;
  size_t hw_count = 0;
  IDXGIAdapter1* adapter = nullptr;
  for (UINT index = 0;
       factory->EnumAdapters1(index, &adapter) != DXGI_ERROR_NOT_FOUND;
       ++index) {
    DXGI_ADAPTER_DESC1 desc{};
    if (SUCCEEDED(adapter->GetDesc1(&desc))) {
      if ((desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE) == 0) {
        ++hw_count;
      }
      out << "  [" << index << "] " << Utf8FromUtf16(desc.Description)
          << " (Vendor=0x" << std::hex << desc.VendorId << ", Device=0x"
          << desc.DeviceId << std::dec
          << ", VRAM=" << (desc.DedicatedVideoMemory / (1024 * 1024))
          << " MiB, Flags=0x" << std::hex << desc.Flags << std::dec << ")\n";
    }
    adapter->Release();
  }
  factory->Release();

  if (hardware_adapter_count_out) {
    *hardware_adapter_count_out = hw_count;
  }
  std::string result = out.str();
  return result.empty() ? "  (no DXGI adapters reported)\n" : result;
}

std::filesystem::path InitEngineLog(RenderMode mode,
                                    const std::string& mode_source,
                                    bool portable_mode,
                                    bool redirect_stderr,
                                    size_t* hardware_adapter_count_out) {
  std::string adapter_summary =
      DescribeGraphicsAdapters(hardware_adapter_count_out);

  std::error_code ec;
  std::filesystem::path logs_dir = ResolveAppDataDir(portable_mode) / L"logs";
  std::filesystem::create_directories(logs_dir, ec);
  std::filesystem::path log_path = logs_dir / L"engine.log";

  std::ofstream out(log_path, std::ios::out | std::ios::trunc);
  if (!out.is_open()) {
    wchar_t temp_dir[MAX_PATH] = {};
    DWORD len = ::GetTempPathW(MAX_PATH, temp_dir);
    std::filesystem::path fallback_dir =
        (len > 0 && len < MAX_PATH)
            ? std::filesystem::path(std::wstring(temp_dir, len))
            : std::filesystem::path(L".");
    log_path = fallback_dir / L"yaas-engine.log";
    out.open(log_path, std::ios::out | std::ios::trunc);
  }

  if (out.is_open()) {
    SYSTEMTIME st{};
    ::GetSystemTime(&st);
    char timestamp[64] = {};
    snprintf(timestamp, sizeof(timestamp), "%04u-%02u-%02uT%02u:%02u:%02uZ",
             st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond);

    out << "YAAS Engine Log (Windows)\n"
        << "Timestamp: " << timestamp << "\n"
        << "Renderer: " << RenderModeLabel(mode) << " [source: " << mode_source
        << "]\n"
        << "DXGI Adapters:\n"
        << adapter_summary
        << "----------------------------------------\n";
    out.close();
  }

  if (redirect_stderr) {
    FILE* unused = nullptr;
    // "aN" appends without handle inheritance so helper daemons (e.g. adb.exe)
    // do not hold engine.log open across restarts.
    if (_wfreopen_s(&unused, log_path.c_str(), L"aN", stderr) == 0) {
      setvbuf(stderr, nullptr, _IONBF, 0);
      intptr_t os_handle = _get_osfhandle(_fileno(stderr));
      if (os_handle != -1) {
        HANDLE h = reinterpret_cast<HANDLE>(os_handle);
        ::SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0);
        ::SetStdHandle(STD_ERROR_HANDLE, h);
      }
    }
  }

  return log_path;
}

// Escapes a single argument according to Win32 CommandLineToArgvW rules.
std::wstring QuoteWinArg(const std::wstring& arg) {
  if (!arg.empty() && arg.find_first_of(L" \t\n\v\"") == std::wstring::npos) {
    return arg;
  }
  std::wstring quoted = L"\"";
  size_t backslashes = 0;
  for (wchar_t ch : arg) {
    if (ch == L'\\') {
      ++backslashes;
    } else if (ch == L'"') {
      quoted.append(backslashes * 2 + 1, L'\\');
      quoted.push_back(L'"');
      backslashes = 0;
    } else {
      quoted.append(backslashes, L'\\');
      quoted.push_back(ch);
      backslashes = 0;
    }
  }
  quoted.append(backslashes * 2, L'\\');
  quoted.push_back(L'"');
  return quoted;
}

bool RelaunchWithFallback(RenderMode fallback,
                          bool portable_mode,
                          const std::vector<std::string>& user_args) {
  std::filesystem::path exe = GetExecutablePath();
  if (exe.empty()) {
    return false;
  }

  SaveFallbackMode(fallback, exe.parent_path(), ResolveAppDataDir(portable_mode));

  std::wstring cmd = QuoteWinArg(exe.wstring());
  for (const auto& arg : user_args) {
    cmd += L" ";
    cmd += QuoteWinArg(Utf16FromUtf8(arg));
  }
  cmd += L" --renderer=";
  cmd += Utf16FromUtf8(RenderModeId(fallback));

  std::vector<wchar_t> mutable_cmd(cmd.begin(), cmd.end());
  mutable_cmd.push_back(L'\0');

  STARTUPINFOW si{};
  si.cb = sizeof(si);
  PROCESS_INFORMATION pi{};
  if (!::CreateProcessW(exe.c_str(), mutable_cmd.data(), nullptr, nullptr,
                        FALSE, 0, nullptr, nullptr, &si, &pi)) {
    return false;
  }
  ::CloseHandle(pi.hThread);
  ::CloseHandle(pi.hProcess);
  return true;
}

void OpenLogInNotepad(const std::filesystem::path& log_path) {
  std::wstring sys_dir(MAX_PATH, L'\0');
  UINT len =
      ::GetSystemDirectoryW(sys_dir.data(), static_cast<UINT>(sys_dir.size()));
  const bool have_sys_dir = (len > 0 && len < sys_dir.size());
  std::filesystem::path notepad =
      have_sys_dir
          ? (std::filesystem::path(sys_dir.substr(0, len)) / L"notepad.exe")
          : std::filesystem::path(L"notepad.exe");

  std::wstring cmd =
      QuoteWinArg(notepad.wstring()) + L" " + QuoteWinArg(log_path.wstring());
  std::vector<wchar_t> mutable_cmd(cmd.begin(), cmd.end());
  mutable_cmd.push_back(L'\0');

  STARTUPINFOW si{};
  si.cb = sizeof(si);
  PROCESS_INFORMATION pi{};
  if (::CreateProcessW(have_sys_dir ? notepad.c_str() : nullptr,
                       mutable_cmd.data(), nullptr, nullptr, FALSE, 0, nullptr,
                       nullptr, &si, &pi)) {
    ::CloseHandle(pi.hThread);
    ::CloseHandle(pi.hProcess);
  }
}

void PresentStartupFailureDialog(
    const std::string& reason,
    RenderMode current_mode,
    bool allow_low_power_fallback,
    bool portable_mode,
    const std::filesystem::path& log_path,
    const std::vector<std::string>& forwarded_args) {
  AppendToEngineLog(log_path, std::string("[YAAS] Startup failure (") +
                                  RenderModeLabel(current_mode) + "): " +
                                  reason);

  auto fallback = NextFallbackMode(current_mode, allow_low_power_fallback);
  std::wstring msg =
      L"YAAS failed to start rendering (" +
      Utf16FromUtf8(RenderModeLabel(current_mode)) + L").\n\n" +
      Utf16FromUtf8(reason) +
      L"\n\nYou can also launch YAAS with --skia, or place a renderer.txt "
      L"file containing 'skia' next to yaas.exe.\n\nLog file:\n" +
      log_path.wstring();

  if (fallback.has_value()) {
    msg += L"\n\nClick Yes to switch to " +
           Utf16FromUtf8(RenderModeLabel(*fallback)) +
           L" and restart, No to open the error log, or Cancel to quit.";
    int response = ::MessageBoxW(
        nullptr, msg.c_str(), L"YAAS - Rendering Error",
        MB_ICONERROR | MB_YESNOCANCEL | MB_DEFBUTTON1 | MB_SETFOREGROUND |
            MB_TOPMOST);
    if (response == IDYES) {
      RelaunchWithFallback(*fallback, portable_mode, forwarded_args);
    } else if (response == IDNO) {
      OpenLogInNotepad(log_path);
    }
  } else {
    msg += L"\n\nWould you like to open the error log in Notepad?";
    int response = ::MessageBoxW(
        nullptr, msg.c_str(), L"YAAS - Rendering Error",
        MB_ICONERROR | MB_YESNO | MB_DEFBUTTON1 | MB_SETFOREGROUND |
            MB_TOPMOST);
    if (response == IDYES) {
      OpenLogInNotepad(log_path);
    }
  }
}

}  // namespace

int APIENTRY wWinMain(_In_ HINSTANCE instance, _In_opt_ HINSTANCE prev,
                      _In_ wchar_t* command_line, _In_ int show_command) {
  bool has_parent_io = HasValidStdStream();
  if (!has_parent_io && ::AttachConsole(ATTACH_PARENT_PROCESS)) {
    has_parent_io = true;
    FILE* unused;
    freopen_s(&unused, "CONOUT$", "w", stdout);
    freopen_s(&unused, "CONOUT$", "w", stderr);

    std::ios::sync_with_stdio();
    FlutterDesktopResyncOutputStreams();
  } else if (!has_parent_io && ::IsDebuggerPresent()) {
    has_parent_io = true;
    CreateAndAttachConsole();
  }

  std::vector<std::string> raw_arguments = GetCommandLineArguments();
  std::vector<std::string> filtered_arguments;
  std::optional<RenderMode> cli_mode;
  bool portable_mode = false;

  for (const auto& arg : raw_arguments) {
    if (arg == "--portable") {
      portable_mode = true;
    }
    if (auto parsed = ParseRendererCliArg(arg)) {
      cli_mode = parsed;
      continue;
    }
    if (HasRendererCliPrefix(arg)) {
      continue;
    }
    filtered_arguments.push_back(arg);
  }

  std::string mode_source = "default";
  RenderMode render_mode = RenderMode::kImpeller;
  std::string env_renderer = Utf8FromUtf16(GetEnvVarW(L"YAAS_RENDERER").c_str());

  if (cli_mode.has_value()) {
    render_mode = *cli_mode;
    mode_source = "cli";
  } else if (!env_renderer.empty()) {
    if (auto parsed = ParseModeToken(env_renderer)) {
      render_mode = *parsed;
      mode_source = "YAAS_RENDERER";
    }
  } else {
    std::filesystem::path exe = GetExecutablePath();
    std::filesystem::path source_path;
    std::optional<RenderMode> file_mode;
    if (!exe.empty()) {
      file_mode = ReadModeFromDir(exe.parent_path(), &source_path);
    }
    if (!file_mode.has_value()) {
      file_mode =
          ReadModeFromDir(ResolveAppDataDir(portable_mode), &source_path);
    }
    if (file_mode.has_value()) {
      render_mode = *file_mode;
      mode_source = Utf8FromUtf16(source_path.c_str());
    }
  }

  size_t hardware_adapter_count = 0;
  std::filesystem::path log_path =
      InitEngineLog(render_mode, mode_source, portable_mode,
                    /*redirect_stderr=*/!has_parent_io, &hardware_adapter_count);
  const bool allow_low_power_fallback = (hardware_adapter_count > 1);

  // Initialize COM, so that it is available for use in the library and/or
  // plugins.
  ::CoInitializeEx(nullptr, COINIT_APARTMENTTHREADED);

  flutter::DartProject project(L"data");
  if (render_mode == RenderMode::kSkia) {
    project.set_impeller_switch(flutter::ImpellerSwitch::Disabled);
  } else if (render_mode == RenderMode::kSoftware) {
    project.set_impeller_switch(flutter::ImpellerSwitch::Disabled);
    project.set_gpu_preference(flutter::GpuPreference::LowPowerPreference);
  }
  project.set_dart_entrypoint_arguments(filtered_arguments);

  HANDLE first_frame_event = ::CreateEventW(nullptr, TRUE, FALSE, nullptr);
  HANDLE shutdown_event = ::CreateEventW(nullptr, TRUE, FALSE, nullptr);
  std::atomic<bool> failure_handled{false};

  FlutterWindow window(project, [first_frame_event, &failure_handled]() {
    if (first_frame_event) {
      ::SetEvent(first_frame_event);
    }
    return !failure_handled.load();
  });

  Win32Window::Point origin(10, 10);
  Win32Window::Size size(1280, 720);
  if (!window.Create(L"YAAS", origin, size)) {
    failure_handled.store(true);
    PresentStartupFailureDialog(
        "Failed to initialize the Flutter window or rendering surface.",
        render_mode, allow_low_power_fallback, portable_mode, log_path,
        filtered_arguments);
    if (first_frame_event) ::CloseHandle(first_frame_event);
    if (shutdown_event) ::CloseHandle(shutdown_event);
    ::CoUninitialize();
    return EXIT_FAILURE;
  }
  window.SetQuitOnClose(true);

  const bool skip_guard =
      (GetEnvVarW(L"YAAS_SKIP_STARTUP_GUARD") == L"1") ||
      ::IsDebuggerPresent();

  std::thread watchdog;
  if (!skip_guard && first_frame_event && shutdown_event) {
    HWND hwnd = window.GetHandle();
    watchdog = std::thread([first_frame_event, shutdown_event, &failure_handled,
                            render_mode, allow_low_power_fallback,
                            portable_mode, log_path, filtered_arguments,
                            hwnd]() {
      HANDLE events[2] = {first_frame_event, shutdown_event};
      DWORD wait_res =
          ::WaitForMultipleObjects(2, events, FALSE, kStartupTimeoutMs);
      if (wait_res == WAIT_TIMEOUT && !failure_handled.exchange(true)) {
        PresentStartupFailureDialog(
            "Timed out waiting 15 seconds for the first rendered frame.",
            render_mode, allow_low_power_fallback, portable_mode, log_path,
            filtered_arguments);
        if (hwnd) {
          ::PostMessageW(hwnd, WM_CLOSE, 0, 0);
        }
        // Exit if the UI message loop is unresponsive.
        if (::WaitForSingleObject(shutdown_event, 1500) == WAIT_TIMEOUT) {
          ::ExitProcess(EXIT_FAILURE);
        }
      }
    });
  }

  ::MSG msg;
  while (::GetMessage(&msg, nullptr, 0, 0)) {
    ::TranslateMessage(&msg);
    ::DispatchMessage(&msg);
  }

  if (shutdown_event) {
    ::SetEvent(shutdown_event);
  }
  if (watchdog.joinable()) {
    watchdog.join();
  }
  if (first_frame_event) {
    ::CloseHandle(first_frame_event);
  }
  if (shutdown_event) {
    ::CloseHandle(shutdown_event);
  }

  ::CoUninitialize();
  return EXIT_SUCCESS;
}
