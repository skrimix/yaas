#ifndef YAAS_NATIVE_STARTUP_RENDERER_H_
#define YAAS_NATIVE_STARTUP_RENDERER_H_

#include <algorithm>
#include <cctype>
#include <filesystem>
#include <fstream>
#include <optional>
#include <string>
#include <string_view>

namespace yaas {

inline constexpr int kStartupTimeoutSeconds = 15;
inline constexpr const char* kRendererConfigFileName = "renderer.txt";

enum class RenderMode {
  kImpeller,
  kSkia,
  kSoftware,
};

inline const char* RenderModeId(RenderMode mode) {
  switch (mode) {
    case RenderMode::kImpeller:
      return "impeller";
    case RenderMode::kSkia:
      return "skia";
    case RenderMode::kSoftware:
      return "software";
  }
  return "impeller";
}

inline std::optional<RenderMode> NextFallbackMode(
    RenderMode current,
    bool allow_software_fallback = true) {
  switch (current) {
    case RenderMode::kImpeller:
      return RenderMode::kSkia;
    case RenderMode::kSkia:
      return allow_software_fallback
                 ? std::optional<RenderMode>(RenderMode::kSoftware)
                 : std::nullopt;
    case RenderMode::kSoftware:
      return std::nullopt;
  }
  return std::nullopt;
}

inline std::string TrimLowerAscii(std::string value) {
  auto is_space = [](unsigned char ch) { return std::isspace(ch) != 0; };
  value.erase(value.begin(),
              std::find_if_not(value.begin(), value.end(), is_space));
  value.erase(std::find_if_not(value.rbegin(), value.rend(), is_space).base(),
              value.end());
  std::transform(value.begin(), value.end(), value.begin(), [](unsigned char c) {
    return static_cast<char>(std::tolower(c));
  });
  return value;
}

inline std::optional<RenderMode> ParseModeToken(const std::string& raw) {
  std::string token = TrimLowerAscii(raw);
  if (token == "impeller" || token == "default") {
    return RenderMode::kImpeller;
  }
  if (token == "skia" || token == "opengl-skia") {
    return RenderMode::kSkia;
  }
  if (token == "software" || token == "sw" || token == "cpu" ||
      token == "low-power") {
    return RenderMode::kSoftware;
  }
  return std::nullopt;
}

inline bool HasRendererCliPrefix(std::string_view arg) {
  constexpr std::string_view kPrefix = "--renderer=";
  return arg.size() >= kPrefix.size() &&
         arg.substr(0, kPrefix.size()) == kPrefix;
}

inline std::optional<RenderMode> ParseRendererCliArg(std::string_view arg) {
  if (arg == "--impeller") {
    return RenderMode::kImpeller;
  }
  if (arg == "--skia" || arg == "--disable-impeller") {
    return RenderMode::kSkia;
  }
  if (arg == "--software") {
    return RenderMode::kSoftware;
  }
  if (HasRendererCliPrefix(arg)) {
    constexpr std::string_view kPrefix = "--renderer=";
    return ParseModeToken(std::string(arg.substr(kPrefix.size())));
  }
  return std::nullopt;
}

inline std::optional<RenderMode> ReadModeFromDir(
    const std::filesystem::path& dir,
    std::filesystem::path* source_path_out) {
  if (dir.empty()) {
    return std::nullopt;
  }
  std::error_code ec;
  std::filesystem::path cfg = dir / kRendererConfigFileName;
  if (!std::filesystem::is_regular_file(cfg, ec)) {
    return std::nullopt;
  }
  std::ifstream in(cfg);
  std::string line;
  if (std::getline(in, line)) {
    if (auto parsed = ParseModeToken(line)) {
      if (source_path_out) {
        *source_path_out = cfg;
      }
      return parsed;
    }
  }
  return std::nullopt;
}

inline bool SaveFallbackMode(RenderMode mode,
                             const std::filesystem::path& launcher_dir,
                             const std::filesystem::path& app_data_dir) {
  std::error_code ec;
  if (!launcher_dir.empty() &&
      std::filesystem::is_regular_file(launcher_dir / kRendererConfigFileName,
                                       ec)) {
    std::ofstream out(launcher_dir / kRendererConfigFileName,
                      std::ios::out | std::ios::trunc);
    if (out.is_open()) {
      out << RenderModeId(mode) << "\n";
      if (out.good()) {
        return true;
      }
    }
  }

  if (app_data_dir.empty()) {
    return false;
  }
  std::filesystem::create_directories(app_data_dir, ec);
  std::ofstream out(app_data_dir / kRendererConfigFileName,
                    std::ios::out | std::ios::trunc);
  if (out.is_open()) {
    out << RenderModeId(mode) << "\n";
    return out.good();
  }
  return false;
}

inline void AppendToEngineLog(const std::filesystem::path& log_path,
                              const std::string& text) {
  if (log_path.empty()) {
    return;
  }
  std::ofstream out(log_path, std::ios::out | std::ios::app);
  if (out.is_open()) {
    out << text << "\n";
  }
}

}  // namespace yaas

#endif  // YAAS_NATIVE_STARTUP_RENDERER_H_
