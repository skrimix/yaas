#include "my_application.h"

#include <fcntl.h>
#include <flutter_linux/flutter_linux.h>
#include <sys/stat.h>
#include <unistd.h>
#ifdef GDK_WINDOWING_X11
#include <gdk/gdkx.h>
#endif

#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <ctime>
#include <filesystem>
#include <fstream>
#include <mutex>
#include <optional>
#include <string>
#include <vector>

#include "flutter/generated_plugin_registrant.h"
#include "startup_renderer.h"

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

const char* RenderModeLabel(RenderMode mode) {
  switch (mode) {
    case RenderMode::kImpeller:
      return "Impeller (OpenGL)";
    case RenderMode::kSkia:
      return "Skia (OpenGL)";
    case RenderMode::kSoftware:
      return "Software (CPU)";
  }
  return "Impeller (OpenGL)";
}

std::filesystem::path ResolveLauncherPath() {
  const char* appimage = std::getenv("APPIMAGE");
  if (appimage && appimage[0] != '\0') {
    std::error_code ec;
    std::filesystem::path p(appimage);
    if (std::filesystem::exists(p, ec)) {
      return p;
    }
  }
  std::error_code ec;
  std::filesystem::path self_exe =
      std::filesystem::read_symlink("/proc/self/exe", ec);
  return ec ? std::filesystem::path() : self_exe;
}

std::filesystem::path ResolveAppDataDir(bool portable_mode) {
  std::filesystem::path launcher = ResolveLauncherPath();
  if (portable_mode && !launcher.empty()) {
    return launcher.parent_path() / "_portable_data";
  }
  const char* data_dir = g_get_user_data_dir();
  if (data_dir && data_dir[0] != '\0') {
    return std::filesystem::path(data_dir) / "YAAS";
  }
  return std::filesystem::path(g_get_tmp_dir()) / "YAAS";
}

bool IsDebuggerAttached() {
  std::ifstream status("/proc/self/status");
  std::string line;
  while (std::getline(status, line)) {
    if (line.rfind("TracerPid:", 0) == 0) {
      return std::strtol(line.c_str() + 10, nullptr, 10) > 0;
    }
  }
  return false;
}

bool ShouldRedirectStderrToLog(int log_fd) {
  struct stat err_st {};
  if (::fstat(STDERR_FILENO, &err_st) != 0) {
    return true;
  }
  // Desktop launchers under systemd/GNOME/KDE attach GUI stderr to a journald
  // stream socket rather than /dev/null; `flutter run` and shell pipes use
  // FIFOs or PTYs and are left untouched.
  if (S_ISSOCK(err_st.st_mode)) {
    return true;
  }
  struct stat null_st {};
  if (::stat("/dev/null", &null_st) == 0 &&
      err_st.st_dev == null_st.st_dev && err_st.st_ino == null_st.st_ino) {
    return true;
  }
  struct stat log_st {};
  if (log_fd >= 0 && ::fstat(log_fd, &log_st) == 0 &&
      err_st.st_dev == log_st.st_dev && err_st.st_ino == log_st.st_ino) {
    return true;
  }
  return false;
}

std::filesystem::path InitEngineLog(RenderMode mode,
                                    const std::string& mode_source,
                                    bool portable_mode,
                                    bool* redirected_out) {
  *redirected_out = false;
  std::error_code ec;
  std::filesystem::path logs_dir = ResolveAppDataDir(portable_mode) / "logs";
  std::filesystem::create_directories(logs_dir, ec);
  std::filesystem::path log_path = logs_dir / "engine.log";

  constexpr int kLogOpenFlags =
      O_WRONLY | O_CREAT | O_TRUNC | O_APPEND | O_CLOEXEC;
  int fd = ::open(log_path.c_str(), kLogOpenFlags, 0644);
  if (fd < 0) {
    log_path = std::filesystem::path(g_get_tmp_dir()) / "yaas-engine.log";
    fd = ::open(log_path.c_str(), kLogOpenFlags, 0644);
  }
  if (fd < 0) {
    return log_path;
  }

  std::time_t now = std::time(nullptr);
  std::tm utc_tm{};
  gmtime_r(&now, &utc_tm);
  char timestamp[64] = {};
  std::strftime(timestamp, sizeof(timestamp), "%Y-%m-%dT%H:%M:%SZ", &utc_tm);

  auto env_or = [](const char* key) -> const char* {
    const char* val = std::getenv(key);
    return (val && val[0] != '\0') ? val : "(unset)";
  };

  std::string header =
      std::string("YAAS Engine Log (Linux)\n") +
      "Timestamp: " + timestamp + "\n" +
      "Renderer: " + RenderModeLabel(mode) + " [source: " + mode_source +
      "]\n" + "XDG_SESSION_TYPE: " + env_or("XDG_SESSION_TYPE") + "\n" +
      "XDG_CURRENT_DESKTOP: " + env_or("XDG_CURRENT_DESKTOP") + "\n" +
      "WAYLAND_DISPLAY: " + env_or("WAYLAND_DISPLAY") + "\n" +
      "DISPLAY: " + env_or("DISPLAY") + "\n" +
      "----------------------------------------\n";
  ssize_t ignored = ::write(fd, header.data(), header.size());
  (void)ignored;

  if (ShouldRedirectStderrToLog(fd)) {
    ::dup2(fd, STDERR_FILENO);
    *redirected_out = true;
  }
  ::close(fd);
  return log_path;
}

void OpenFileInDefaultApp(const std::filesystem::path& path) {
  g_autoptr(GError) uri_error = nullptr;
  g_autofree gchar* uri = g_filename_to_uri(path.c_str(), nullptr, &uri_error);
  if (uri != nullptr &&
      g_app_info_launch_default_for_uri(uri, nullptr, nullptr)) {
    return;
  }
  gchar* argv[] = {const_cast<gchar*>("xdg-open"),
                   const_cast<gchar*>(path.c_str()), nullptr};
  g_spawn_async(nullptr, argv, nullptr, G_SPAWN_SEARCH_PATH, nullptr, nullptr,
                nullptr, nullptr);
}

bool IsFatalStartupGlibMessage(const char* message) {
  return std::strstr(message, "Failed to create OpenGL context") != nullptr ||
         std::strstr(message, "Failed to realize OpenGL context") != nullptr ||
         std::strstr(message, "Failed to create EGL context") != nullptr ||
         std::strstr(message, "Failed to setup compositor shaders") !=
             nullptr ||
         std::strstr(message, "Failed to start Flutter engine") != nullptr;
}

struct StartupLogWatchState {
  MyApplication* app = nullptr;
  std::string log_path;
  std::string fatal_warning;
  bool stderr_redirected = false;
  bool fast_fail_scheduled = false;
};

std::mutex g_startup_log_mutex;
StartupLogWatchState g_startup_log_state;

}  // namespace

struct _MyApplication {
  GtkApplication parent_instance;
  char** dart_entrypoint_arguments;
  GtkWindow* main_window;
  RenderMode render_mode;
  bool portable_mode;
  bool first_frame_rendered;
  bool failure_handled;
  bool stderr_redirected_to_log;
  guint watchdog_source_id;
  char* log_file_path;
};

G_DEFINE_TYPE(MyApplication, my_application, GTK_TYPE_APPLICATION)

static void present_startup_failure_dialog(MyApplication* self,
                                           const std::string& reason);

static void detach_startup_log_handler(MyApplication* self) {
  bool was_active = false;
  {
    std::lock_guard<std::mutex> lock(g_startup_log_mutex);
    if (g_startup_log_state.app == self) {
      g_startup_log_state = StartupLogWatchState{};
      was_active = true;
    }
  }
  if (was_active) {
    g_log_set_default_handler(g_log_default_handler, nullptr);
  }
}

static gboolean on_fast_fail_idle_cb(gpointer user_data) {
  MyApplication* self = MY_APPLICATION(user_data);
  if (!self->first_frame_rendered && !self->failure_handled) {
    std::string detail;
    {
      std::lock_guard<std::mutex> lock(g_startup_log_mutex);
      detail = g_startup_log_state.fatal_warning;
    }
    if (detail.empty()) {
      detail = "Failed to initialize OpenGL rendering context.";
    }
    present_startup_failure_dialog(
        self, "Flutter could not initialize its window rendering context:\n" +
                  detail);
  }
  return G_SOURCE_REMOVE;
}

static void startup_glib_log_handler(const gchar* log_domain,
                                     GLogLevelFlags log_level,
                                     const gchar* message,
                                     gpointer user_data) {
  g_log_default_handler(log_domain, log_level, message, user_data);

  if (!message || (log_level & (G_LOG_LEVEL_WARNING | G_LOG_LEVEL_CRITICAL |
                                G_LOG_LEVEL_ERROR)) == 0) {
    return;
  }

  std::string log_path_copy;
  MyApplication* schedule_for_app = nullptr;
  const bool is_fatal = IsFatalStartupGlibMessage(message);

  {
    std::lock_guard<std::mutex> lock(g_startup_log_mutex);
    if (!g_startup_log_state.app) {
      return;
    }
    if (!g_startup_log_state.stderr_redirected &&
        !g_startup_log_state.log_path.empty()) {
      log_path_copy = g_startup_log_state.log_path;
    }
    if (is_fatal) {
      if (g_startup_log_state.fatal_warning.empty()) {
        g_startup_log_state.fatal_warning = message;
      }
      if (!g_startup_log_state.fast_fail_scheduled) {
        g_startup_log_state.fast_fail_scheduled = true;
        schedule_for_app =
            MY_APPLICATION(g_object_ref(g_startup_log_state.app));
      }
    }
  }

  if (!log_path_copy.empty()) {
    AppendToEngineLog(log_path_copy,
                      std::string("[GLib] ") +
                          (log_domain ? log_domain : "default") + ": " +
                          message);
  }

  if (schedule_for_app != nullptr) {
    g_timeout_add_full(G_PRIORITY_DEFAULT, 300, on_fast_fail_idle_cb,
                       schedule_for_app, g_object_unref);
  }
}

static void mark_first_frame_rendered(MyApplication* self) {
  if (self->first_frame_rendered) {
    return;
  }
  self->first_frame_rendered = true;
  if (self->watchdog_source_id != 0) {
    g_source_remove(self->watchdog_source_id);
    self->watchdog_source_id = 0;
  }
  detach_startup_log_handler(self);
}

static void on_view_first_frame_cb(FlView* view, gpointer user_data) {
  (void)view;
  mark_first_frame_rendered(MY_APPLICATION(user_data));
}

static bool relaunch_with_fallback(MyApplication* self, RenderMode fallback) {
  std::filesystem::path launcher = ResolveLauncherPath();
  if (launcher.empty()) {
    return false;
  }

  SaveFallbackMode(fallback, launcher.parent_path(),
                   ResolveAppDataDir(self->portable_mode));

  std::string exe = launcher.string();
  std::string flag = std::string("--renderer=") + RenderModeId(fallback);
  std::vector<gchar*> spawn_argv;
  spawn_argv.push_back(const_cast<gchar*>(exe.c_str()));
  if (self->dart_entrypoint_arguments) {
    for (char** p = self->dart_entrypoint_arguments; *p != nullptr; ++p) {
      spawn_argv.push_back(*p);
    }
  }
  spawn_argv.push_back(const_cast<gchar*>(flag.c_str()));
  spawn_argv.push_back(nullptr);

  g_autoptr(GError) err = nullptr;
  if (!g_spawn_async(nullptr, spawn_argv.data(), nullptr, G_SPAWN_DEFAULT,
                     nullptr, nullptr, nullptr, &err)) {
    if (self->log_file_path && err) {
      AppendToEngineLog(self->log_file_path,
                        std::string("[YAAS] Relaunch failed: ") + err->message);
    }
    return false;
  }
  return true;
}

static void present_startup_failure_dialog(MyApplication* self,
                                           const std::string& reason) {
  if (self->failure_handled) {
    return;
  }
  self->failure_handled = true;

  if (self->watchdog_source_id != 0) {
    g_source_remove(self->watchdog_source_id);
    self->watchdog_source_id = 0;
  }
  detach_startup_log_handler(self);

  std::string log_path = self->log_file_path ? self->log_file_path : "";
  AppendToEngineLog(log_path, std::string("[YAAS] Startup failure (") +
                                  RenderModeLabel(self->render_mode) + "): " +
                                  reason);
  if (!self->stderr_redirected_to_log) {
    std::fprintf(stderr, "[YAAS] Startup rendering failed (%s): %s\nLog: %s\n",
                 RenderModeLabel(self->render_mode), reason.c_str(),
                 log_path.c_str());
  }

  constexpr int kResponseFallback = 100;
  constexpr int kResponseOpenLog = 101;
  auto fallback = NextFallbackMode(self->render_mode);

  GtkWidget* dialog = gtk_message_dialog_new(
      self->main_window, GTK_DIALOG_MODAL, GTK_MESSAGE_ERROR, GTK_BUTTONS_NONE,
      "YAAS failed to start rendering (%s)",
      RenderModeLabel(self->render_mode));
  gtk_window_set_title(GTK_WINDOW(dialog), "YAAS - Rendering Error");
  gtk_message_dialog_format_secondary_text(
      GTK_MESSAGE_DIALOG(dialog),
      "%s\n\nYou can also launch YAAS with --skia or --software, or place a "
      "renderer.txt file containing 'skia' or 'software' next to the app.\n\n"
      "Log file:\n%s",
      reason.c_str(), log_path.c_str());

  gtk_dialog_add_button(GTK_DIALOG(dialog), "Quit", GTK_RESPONSE_CLOSE);
  gtk_dialog_add_button(GTK_DIALOG(dialog), "Open Error Log", kResponseOpenLog);
  if (fallback.has_value()) {
    std::string btn_label = std::string("Switch to ") +
                            RenderModeLabel(*fallback) + " & Restart";
    GtkWidget* btn = gtk_dialog_add_button(GTK_DIALOG(dialog),
                                           btn_label.c_str(), kResponseFallback);
    gtk_dialog_set_default_response(GTK_DIALOG(dialog), kResponseFallback);
    if (btn != nullptr) {
      gtk_widget_grab_default(btn);
    }
  } else {
    gtk_dialog_set_default_response(GTK_DIALOG(dialog), kResponseOpenLog);
  }

  gint response = gtk_dialog_run(GTK_DIALOG(dialog));
  gtk_widget_destroy(dialog);

  if (response == kResponseFallback && fallback.has_value()) {
    relaunch_with_fallback(self, *fallback);
  } else if (response == kResponseOpenLog && !log_path.empty()) {
    OpenFileInDefaultApp(log_path);
  }

  g_application_quit(G_APPLICATION(self));
}

static gboolean on_startup_timeout_cb(gpointer user_data) {
  MyApplication* self = MY_APPLICATION(user_data);
  self->watchdog_source_id = 0;
  if (!self->first_frame_rendered && !self->failure_handled) {
    present_startup_failure_dialog(
        self, "Timed out waiting 15 seconds for the first rendered frame.");
  }
  return G_SOURCE_REMOVE;
}

// Implements GApplication::activate.
static void my_application_activate(GApplication* application) {
  MyApplication* self = MY_APPLICATION(application);
  GtkWindow* window =
      GTK_WINDOW(gtk_application_window_new(GTK_APPLICATION(application)));
  self->main_window = window;

  // This only works for X11/XWayland. Too bad.
  std::error_code ec;
  std::filesystem::path exec_dir =
      std::filesystem::canonical(
          std::filesystem::read_symlink("/proc/self/exe", ec), ec)
          .parent_path();
  if (!ec) {
    std::filesystem::path icon_path =
        exec_dir / "data/flutter_assets/assets/png/app_icon.png";
    gtk_window_set_icon_from_file(GTK_WINDOW(window), icon_path.c_str(),
                                  nullptr);
  }

  // Use a header bar when running in GNOME as this is the common style used
  // by applications and is the setup most users will be using (e.g. Ubuntu
  // desktop).
  // If running on X and not using GNOME then just use a traditional title bar
  // in case the window manager does more exotic layout, e.g. tiling.
  // If running on Wayland assume the header bar will work (may need changing
  // if future cases occur).
  gboolean use_header_bar =
      g_strcmp0(g_getenv("XDG_CURRENT_DESKTOP"), "GNOME") == 0;
#ifdef GDK_WINDOWING_X11
  GdkScreen* screen = gtk_window_get_screen(window);
  if (GDK_IS_X11_SCREEN(screen)) {
    const gchar* wm_name = gdk_x11_screen_get_window_manager_name(screen);
    if (g_strcmp0(wm_name, "GNOME Shell") != 0) {
      use_header_bar = FALSE;
    }
  }
#endif
  if (use_header_bar) {
    GtkHeaderBar* header_bar = GTK_HEADER_BAR(gtk_header_bar_new());
    gtk_widget_show(GTK_WIDGET(header_bar));
    gtk_header_bar_set_title(header_bar, "YAAS");
    gtk_header_bar_set_show_close_button(header_bar, TRUE);
    gtk_window_set_titlebar(window, GTK_WIDGET(header_bar));
  } else {
    gtk_window_set_title(window, "YAAS");
  }

  gtk_window_set_default_size(window, 1280, 720);
  gtk_widget_show(GTK_WIDGET(window));

  if (self->render_mode == RenderMode::kSoftware) {
    g_setenv("FLUTTER_LINUX_RENDERER", "software", TRUE);
  } else {
    g_unsetenv("FLUTTER_LINUX_RENDERER");
  }

  const char* skip_guard = std::getenv("YAAS_SKIP_STARTUP_GUARD");
  const bool enable_watchdog =
      !(skip_guard && std::strcmp(skip_guard, "1") == 0) &&
      !IsDebuggerAttached();
  if (enable_watchdog) {
    {
      std::lock_guard<std::mutex> lock(g_startup_log_mutex);
      g_startup_log_state.app = self;
      g_startup_log_state.log_path =
          self->log_file_path ? self->log_file_path : "";
      g_startup_log_state.stderr_redirected = self->stderr_redirected_to_log;
      g_startup_log_state.fatal_warning.clear();
      g_startup_log_state.fast_fail_scheduled = false;
    }
    g_log_set_default_handler(startup_glib_log_handler, nullptr);
    self->watchdog_source_id =
        g_timeout_add_seconds(kStartupTimeoutSeconds, on_startup_timeout_cb,
                              self);
  }

  g_autoptr(FlDartProject) project = fl_dart_project_new();
  fl_dart_project_set_dart_entrypoint_arguments(
      project, self->dart_entrypoint_arguments);
  // Software rendering on Flutter Linux uses a Skia software canvas, so
  // Impeller must also be disabled in kSoftware mode to avoid DlText crashes.
  fl_dart_project_set_enable_impeller(
      project, self->render_mode == RenderMode::kImpeller ? TRUE : FALSE);

  FlView* view = fl_view_new(project);
  g_signal_connect(view, "first-frame", G_CALLBACK(on_view_first_frame_cb),
                   self);

  gtk_widget_show(GTK_WIDGET(view));
  gtk_container_add(GTK_CONTAINER(window), GTK_WIDGET(view));

  fl_register_plugins(FL_PLUGIN_REGISTRY(view));

  gtk_widget_grab_focus(GTK_WIDGET(view));
}

// Implements GApplication::local_command_line.
static gboolean my_application_local_command_line(GApplication* application,
                                                  gchar*** arguments,
                                                  int* exit_status) {
  MyApplication* self = MY_APPLICATION(application);

  std::optional<RenderMode> cli_mode;
  std::vector<std::string> filtered_args;
  for (int i = 1; (*arguments)[i] != nullptr; ++i) {
    const char* arg = (*arguments)[i];
    if (std::strcmp(arg, "--portable") == 0) {
      self->portable_mode = true;
    }
    if (auto parsed = ParseRendererCliArg(arg)) {
      cli_mode = parsed;
      continue;
    }
    if (HasRendererCliPrefix(arg)) {
      continue;
    }
    filtered_args.emplace_back(arg);
  }

  std::string mode_source = "default";
  RenderMode resolved_mode = RenderMode::kImpeller;
  const char* env_linux_renderer = std::getenv("FLUTTER_LINUX_RENDERER");
  const char* env_yaas_renderer = std::getenv("YAAS_RENDERER");

  if (cli_mode.has_value()) {
    resolved_mode = *cli_mode;
    mode_source = "cli";
  } else if (env_yaas_renderer && env_yaas_renderer[0] != '\0') {
    if (auto parsed = ParseModeToken(env_yaas_renderer)) {
      resolved_mode = *parsed;
      mode_source = "YAAS_RENDERER";
    }
  } else if (env_linux_renderer &&
             std::strcmp(env_linux_renderer, "software") == 0) {
    resolved_mode = RenderMode::kSoftware;
    mode_source = "FLUTTER_LINUX_RENDERER";
  } else {
    std::filesystem::path launcher = ResolveLauncherPath();
    std::filesystem::path source_path;
    std::optional<RenderMode> file_mode;
    if (!launcher.empty()) {
      file_mode = ReadModeFromDir(launcher.parent_path(), &source_path);
    }
    if (!file_mode.has_value()) {
      file_mode =
          ReadModeFromDir(ResolveAppDataDir(self->portable_mode), &source_path);
    }
    if (file_mode.has_value()) {
      resolved_mode = *file_mode;
      mode_source = source_path.string();
    }
  }

  self->render_mode = resolved_mode;
  std::filesystem::path log_path = InitEngineLog(
      resolved_mode, mode_source, self->portable_mode,
      &self->stderr_redirected_to_log);
  self->log_file_path = g_strdup(log_path.c_str());

  self->dart_entrypoint_arguments = g_new0(char*, filtered_args.size() + 1);
  for (size_t i = 0; i < filtered_args.size(); ++i) {
    self->dart_entrypoint_arguments[i] = g_strdup(filtered_args[i].c_str());
  }

  g_autoptr(GError) error = nullptr;
  if (!g_application_register(application, nullptr, &error)) {
    g_warning("Failed to register: %s", error->message);
    *exit_status = 1;
    return TRUE;
  }

  g_application_activate(application);
  *exit_status = 0;

  return TRUE;
}

// Implements GApplication::startup.
static void my_application_startup(GApplication* application) {
  G_APPLICATION_CLASS(my_application_parent_class)->startup(application);
}

// Implements GApplication::shutdown.
static void my_application_shutdown(GApplication* application) {
  G_APPLICATION_CLASS(my_application_parent_class)->shutdown(application);
}

// Implements GObject::dispose.
static void my_application_dispose(GObject* object) {
  MyApplication* self = MY_APPLICATION(object);
  detach_startup_log_handler(self);
  if (self->watchdog_source_id != 0) {
    g_source_remove(self->watchdog_source_id);
    self->watchdog_source_id = 0;
  }
  g_clear_pointer(&self->dart_entrypoint_arguments, g_strfreev);
  g_clear_pointer(&self->log_file_path, g_free);
  G_OBJECT_CLASS(my_application_parent_class)->dispose(object);
}

static void my_application_class_init(MyApplicationClass* klass) {
  G_APPLICATION_CLASS(klass)->activate = my_application_activate;
  G_APPLICATION_CLASS(klass)->local_command_line =
      my_application_local_command_line;
  G_APPLICATION_CLASS(klass)->startup = my_application_startup;
  G_APPLICATION_CLASS(klass)->shutdown = my_application_shutdown;
  G_OBJECT_CLASS(klass)->dispose = my_application_dispose;
}

static void my_application_init(MyApplication* self) {
  self->dart_entrypoint_arguments = nullptr;
  self->main_window = nullptr;
  self->render_mode = RenderMode::kImpeller;
  self->portable_mode = false;
  self->first_frame_rendered = false;
  self->failure_handled = false;
  self->stderr_redirected_to_log = false;
  self->watchdog_source_id = 0;
  self->log_file_path = nullptr;
}

MyApplication* my_application_new() {
  // Set the program name to the application ID, which helps various systems
  // like GTK and desktop environments map this running application to its
  // corresponding .desktop file. This ensures better integration by allowing
  // the application to be recognized beyond its binary name.
  g_set_prgname(APPLICATION_ID);

  return MY_APPLICATION(g_object_new(my_application_get_type(),
                                     "application-id", APPLICATION_ID, "flags",
                                     G_APPLICATION_NON_UNIQUE, nullptr));
}
