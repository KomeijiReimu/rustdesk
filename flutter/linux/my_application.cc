#include "my_application.h"

#include "bump_mouse.h"

#include <flutter_linux/flutter_linux.h>
#ifdef GDK_WINDOWING_X11
#include <gdk/gdkx.h>
#endif
#if defined(__aarch64__) && defined(GDK_WINDOWING_WAYLAND) && defined(GDK_WINDOWING_X11)
#include <gdk/gdkwayland.h>
#define HAS_ARM64_XWAYLAND_FALLBACK
#endif
#if defined(GDK_WINDOWING_WAYLAND) && defined(HAS_KEYBOARD_SHORTCUTS_INHIBIT)
#include "wayland_shortcuts_inhibit.h"
#endif

#include <desktop_multi_window/desktop_multi_window_plugin.h>
#include <memory>
#include <string>

#include "flutter/generated_plugin_registrant.h"

struct _MyApplication {
  GtkApplication parent_instance;
  char** dart_entrypoint_arguments;
  FlMethodChannel* host_channel;
  FlMethodChannel* cm_drop_bar_channel;
};

G_DEFINE_TYPE(MyApplication, my_application, GTK_TYPE_APPLICATION)

void host_channel_call_handler(FlMethodChannel* channel, FlMethodCall* method_call, gpointer user_data);

GtkWidget *find_gl_area(GtkWidget *widget);
void try_set_transparent(GtkWindow* window, GdkScreen* screen, FlView* view);

// Added in Flutter 3.27. Declared weak so that this builds with Flutter 3.24,
// where it is NULL.
extern "C" void fl_view_set_background_color(FlView* view,
                                             const GdkRGBA* color)
    __attribute__((weak));

extern bool gIsConnectionManager;

namespace {

const char* cm_bar_string(FlValue* value) {
  return value && fl_value_get_type(value) == FL_VALUE_TYPE_STRING
             ? fl_value_get_string(value) : "";
}

bool cm_bar_token_valid(const std::string& token) {
  return !token.empty() && token[0] != '0' &&
         (token.size() < 20 || (token.size() == 20 && token <= "18446744073709551615")) &&
         token.find_first_not_of("0123456789") == std::string::npos;
}

bool cm_bar_files(GtkSelectionData* selection, FlValue* paths) {
  if (gtk_selection_data_get_target(selection) !=
      gdk_atom_intern_static_string("text/uri-list")) return false;
  g_auto(GStrv) uris = gtk_selection_data_get_uris(selection);
  if (!uris || !uris[0]) return false;
  constexpr auto file_types = static_cast<GFileTest>(G_FILE_TEST_IS_REGULAR | G_FILE_TEST_IS_DIR);
  for (gchar** uri = uris; *uri; ++uri) {
    g_autofree gchar* host = nullptr;
    g_autofree gchar* path = g_filename_from_uri(*uri, &host, nullptr);
    if (!path || (host && *host && g_ascii_strcasecmp(host, "localhost") != 0) ||
        !g_path_is_absolute(path) || !g_utf8_validate(path, -1, nullptr) ||
        !g_file_test(path, file_types)) {
      return false;
    }
    fl_value_append_take(paths, fl_value_new_string(path));
  }
  return true;
}

// Only the copy acknowledgement can outlive the window. It holds no channel,
// widget or token and can never deliver another drop to Flutter.
struct CmFileDrop {
  CmFileDrop(GdkDragContext* drag, guint32 timestamp)
      : context(GDK_DRAG_CONTEXT(g_object_ref(drag))), time(timestamp) {}
  ~CmFileDrop() {
    gtk_drag_finish(context, accepted, FALSE, time);
    g_object_unref(context);
  }

  static void Reply(GObject* source, GAsyncResult* result, gpointer data) {
    std::unique_ptr<CmFileDrop> drop(static_cast<CmFileDrop*>(data));
    g_autoptr(GError) error = nullptr;
    g_autoptr(FlMethodResponse) response = fl_method_channel_invoke_method_finish(
        FL_METHOD_CHANNEL(source), result, &error);
    if (response && FL_IS_METHOD_SUCCESS_RESPONSE(response)) {
      FlValue* value = fl_method_success_response_get_result(FL_METHOD_SUCCESS_RESPONSE(response));
      drop->accepted = value && fl_value_get_type(value) == FL_VALUE_TYPE_BOOL &&
                       fl_value_get_bool(value);
    }
  }

  GdkDragContext* context;
  guint32 time;
  // Same clock as CLOCK_MONOTONIC in the server. Selection data can be slow.
  const gint64 dropped_at = g_get_monotonic_time() / 1000;
  bool accepted = false;
};

struct CmDropBar {
  CmDropBar(GtkWindow* cm, FlMethodChannel* channel) : owner(cm), channel(channel) {
    g_signal_connect(owner, "destroy", G_CALLBACK(OwnerDestroyed), this);
  }
  ~CmDropBar() {
    if (owner) g_signal_handlers_disconnect_by_data(owner, this);
    Close();
  }

  GtkWindow* owner;
  FlMethodChannel* channel;  // Owns this handler.
  GtkWidget* window = nullptr;
  std::string token;
  std::unique_ptr<CmFileDrop> pending;

  static void OwnerDestroyed(GtkWidget*, CmDropBar* bar) {
    bar->owner = nullptr;
    bar->Close();
  }

  void Close() {
    if (!window) return;
    GtkWidget* old = window;
    window = nullptr;
    g_signal_handlers_disconnect_by_data(old, this);
    pending.reset();
    if (!gtk_widget_in_destruction(old)) gtk_widget_destroy(old);
  }

  static void Cancel(GtkWidget*, CmDropBar* bar) {
    g_autoptr(FlValue) arg = fl_value_new_string(bar->token.c_str());
    bar->Close();
    fl_method_channel_invoke_method(bar->channel, "cancel", arg, nullptr, nullptr, nullptr);
  }

  static gboolean Drop(GtkWidget* widget, GdkDragContext* context, gint, gint,
                       guint time, CmDropBar* bar) {
    if (bar->pending) return FALSE;
    GdkEvent* event = gtk_get_current_event();
    if (!event) return FALSE;
    // XDND itself uses XSendEvent client messages. Match GTK's active drop
    // and its destination rather than rejecting genuine X11 file drags.
    const bool native_drop = event->type == GDK_DROP_START && event->dnd.context == context &&
                             event->dnd.window == gtk_widget_get_window(widget) &&
                             (!event->dnd.send_event ||
                              gdk_drag_context_get_protocol(context) == GDK_DRAG_PROTO_XDND);
    gdk_event_free(event);
    GdkAtom target = gtk_drag_dest_find_target(widget, context, nullptr);
    if (!native_drop || target == GDK_NONE ||
        !(gdk_drag_context_get_actions(context) & GDK_ACTION_COPY)) return FALSE;
    bar->pending = std::make_unique<CmFileDrop>(context, time);
    gtk_drag_get_data(widget, context, target, time);
    return TRUE;
  }

  static void Receive(GtkWidget* widget, GdkDragContext* context, gint, gint,
                      GtkSelectionData* selection, guint, guint, CmDropBar* bar) {
    if (!bar->pending || bar->pending->context != context) return;
    g_autoptr(FlValue) paths = fl_value_new_list();
    if (!cm_bar_files(selection, paths)) {
      Cancel(widget, bar);
      return;
    }
    g_autoptr(FlValue) args = fl_value_new_map();
    fl_value_set_string_take(args, "token", fl_value_new_string(bar->token.c_str()));
    fl_value_set_string_take(args, "droppedAt",
        fl_value_new_string(std::to_string(bar->pending->dropped_at).c_str()));
    fl_value_set_string_take(args, "paths", fl_value_ref(paths));
    CmFileDrop* drop = bar->pending.release();
    bar->Close();
    fl_method_channel_invoke_method(bar->channel, "drop", args, nullptr, CmFileDrop::Reply, drop);
  }

  bool Show(const std::string& next, const char* label, const char* cancel) {
    if (!owner || !*label || !*cancel || !cm_bar_token_valid(next)) return false;
    if (token == next) return window != nullptr;
    GdkDisplay* display = gtk_widget_get_display(GTK_WIDGET(owner));
    if (!display || gdk_display_is_closed(display)) return false;
    constexpr gint bar_width = 360, bar_height = 64;
    // Wayland doesn't expose global pointer coordinates or top-level placement.
#ifdef GDK_WINDOWING_X11
    GdkRectangle work{};
    if (GDK_IS_X11_DISPLAY(display)) {
#if GTK_CHECK_VERSION(3, 20, 0)
      GdkSeat* seat = gdk_display_get_default_seat(display);
      GdkDevice* pointer = seat ? gdk_seat_get_pointer(seat) : nullptr;
#else
      GdkDevice* pointer = gdk_device_manager_get_client_pointer(
          gdk_display_get_device_manager(display));
#endif
      if (!pointer) return false;
      gint px, py;
      GdkScreen* screen;
      gdk_device_get_position(pointer, &screen, &px, &py);
#if GTK_CHECK_VERSION(3, 22, 0)
      GdkMonitor* monitor = gdk_display_get_monitor_at_point(display, px, py);
      if (!monitor) return false;
      gdk_monitor_get_workarea(monitor, &work);
#else
      gdk_screen_get_monitor_workarea(screen,
          gdk_screen_get_monitor_at_point(screen, px, py), &work);
#endif
    }
#endif
    Close();
    token = next;
    window = gtk_window_new(GTK_WINDOW_TOPLEVEL);
    GtkWindow* win = GTK_WINDOW(window);
    gtk_window_set_screen(win, gtk_window_get_screen(owner));
    gtk_window_set_decorated(win, FALSE);
    gtk_window_set_type_hint(win, GDK_WINDOW_TYPE_HINT_NOTIFICATION);
    gtk_window_set_accept_focus(win, FALSE);
    gtk_window_set_focus_on_map(win, FALSE);
    gtk_window_set_keep_above(win, TRUE);
    gtk_window_set_skip_taskbar_hint(win, TRUE);
    gtk_window_set_skip_pager_hint(win, TRUE);
    gtk_window_set_resizable(win, FALSE);
    gtk_window_set_default_size(win, bar_width, bar_height);
    GtkWidget* row = gtk_box_new(GTK_ORIENTATION_HORIZONTAL, 12);
    gtk_container_set_border_width(GTK_CONTAINER(row), 10);
    gtk_container_add(GTK_CONTAINER(window), row);
    GtkWidget* prompt = gtk_label_new(label);
    gtk_label_set_line_wrap(GTK_LABEL(prompt), TRUE);
    gtk_label_set_line_wrap_mode(GTK_LABEL(prompt), PANGO_WRAP_WORD_CHAR);
    gtk_label_set_max_width_chars(GTK_LABEL(prompt), 26);
    gtk_box_pack_start(GTK_BOX(row), prompt, TRUE, TRUE, 0);
    GtkWidget* button = gtk_button_new_with_label(cancel);
    gtk_widget_set_can_focus(button, FALSE);
    gtk_box_pack_end(GTK_BOX(row), button, FALSE, FALSE, 0);
    g_signal_connect_object(button, "clicked", G_CALLBACK(gtk_widget_destroy), window,
                            G_CONNECT_SWAPPED);
    gchar uri_list[] = "text/uri-list";
    GtkTargetEntry target{uri_list, GTK_TARGET_OTHER_APP, 0};
    auto flags = static_cast<GtkDestDefaults>(GTK_DEST_DEFAULT_MOTION | GTK_DEST_DEFAULT_HIGHLIGHT);
    gtk_drag_dest_set(window, flags, &target, 1, GDK_ACTION_COPY);
    g_signal_connect(window, "drag-drop", G_CALLBACK(Drop), this);
    g_signal_connect(window, "drag-data-received", G_CALLBACK(Receive), this);
    // X11 PointerRoot can send focus-out on pointer exit even to this
    // non-activating target. Neither that nor drag-leave ends a session;
    // the controller handles real focus loss and the CM sends hide(token).
    g_signal_connect(window, "destroy", G_CALLBACK(Cancel), this);
#ifdef GDK_WINDOWING_X11
    if (GDK_IS_X11_DISPLAY(display)) {
      gtk_window_move(win, work.x + (work.width - bar_width) / 2, work.y + 16);
    }
#endif
    gtk_widget_show_all(window);
    if (window && gtk_widget_get_mapped(window)) return true;
    Close();
    return false;
  }

  bool Hide(const std::string& current) {
    if (current.empty() || current != token) return false;
    token.clear();
    Close();
    return true;
  }
};

void cm_drop_bar_call(FlMethodChannel*, FlMethodCall* call, gpointer data) {
  auto* bar = static_cast<CmDropBar*>(data);
  FlValue* args = fl_method_call_get_args(call);
  const char* method = fl_method_call_get_name(call);
  bool ok = false;
  if (strcmp(method, "show") == 0 && args && fl_value_get_type(args) == FL_VALUE_TYPE_MAP) {
    ok = bar->Show(cm_bar_string(fl_value_lookup_string(args, "token")),
                   cm_bar_string(fl_value_lookup_string(args, "label")),
                   cm_bar_string(fl_value_lookup_string(args, "cancel")));
  } else if (strcmp(method, "hide") == 0) {
    ok = bar->Hide(cm_bar_string(args));
  }
  g_autoptr(FlValue) value = fl_value_new_bool(ok);
  g_autoptr(GError) error = nullptr;
  if (!fl_method_call_respond_success(call, value, &error)) {
    g_warning("Failed to respond to CM drop bar call: %s", error->message);
  }
}

}  // namespace

// --- Side mouse button support (back/forward) ---
// Flutter's Linux embedder doesn't deliver X11 button 8/9 events to Dart.
// We intercept them via GDK and forward through a dedicated platform channel.

static const char* kSideButtonChannelName = "org.rustdesk.rustdesk/side_buttons";

static gboolean on_side_button_event(GtkWidget* widget, GdkEventButton* event, gpointer user_data) {
  if (event->button != 8 && event->button != 9) {
    return FALSE;
  }
  // Ignore GDK_2BUTTON_PRESS / GDK_3BUTTON_PRESS (double/triple-click synthetic
  // events) - only handle real press and release.
  if (event->type != GDK_BUTTON_PRESS && event->type != GDK_BUTTON_RELEASE) {
    return FALSE;
  }

  FlMethodChannel* channel = FL_METHOD_CHANNEL(user_data);
  if (channel == NULL) return FALSE;

  g_autoptr(FlValue) args = fl_value_new_map();
  fl_value_set_string_take(args, "button",
    fl_value_new_string(event->button == 8 ? "back" : "forward"));
  fl_value_set_string_take(args, "type",
    fl_value_new_string(event->type == GDK_BUTTON_PRESS ? "down" : "up"));

  fl_method_channel_invoke_method(channel, "onSideMouseButton", args,
    NULL, NULL, NULL);

  return TRUE;
}

static FlMethodChannel* side_buttons_create_channel(FlEngine* engine) {
  g_autoptr(FlStandardMethodCodec) codec = fl_standard_method_codec_new();
  return fl_method_channel_new(
    fl_engine_get_binary_messenger(engine),
    kSideButtonChannelName,
    FL_METHOD_CODEC(codec));
}

static void side_buttons_channel_destroy(gpointer data) {
  g_object_unref(data);
}

static void side_buttons_init_for_window(GtkWindow* window, FlMethodChannel* channel) {
  // Guard against double-initialization (would leave dangling signal user_data).
  if (g_object_get_data(G_OBJECT(window), "side-buttons-channel") != NULL) return;

  gtk_widget_add_events(GTK_WIDGET(window),
    GDK_BUTTON_PRESS_MASK | GDK_BUTTON_RELEASE_MASK);
  // Store channel on the window so it stays alive and is freed with the window.
  g_object_set_data_full(G_OBJECT(window), "side-buttons-channel",
    g_object_ref(channel), side_buttons_channel_destroy);
  g_signal_connect(window, "button-press-event",
    G_CALLBACK(on_side_button_event), channel);
  g_signal_connect(window, "button-release-event",
    G_CALLBACK(on_side_button_event), channel);
}

static void on_subwindow_created(FlPluginRegistry* registry) {
#if defined(GDK_WINDOWING_WAYLAND) && defined(HAS_KEYBOARD_SHORTCUTS_INHIBIT)
  wayland_shortcuts_inhibit_register_channel(FL_VIEW(registry));
#endif
  // Set up side button forwarding for sub-windows.
  if (registry == NULL || !FL_IS_VIEW(registry)) return;
  FlView* view = FL_VIEW(registry);
  GtkWidget* toplevel = gtk_widget_get_toplevel(GTK_WIDGET(view));
  if (toplevel != NULL && GTK_IS_WINDOW(toplevel)) {
    FlMethodChannel* channel = side_buttons_create_channel(fl_view_get_engine(view));
    if (channel == NULL) return;
    side_buttons_init_for_window(GTK_WINDOW(toplevel), channel);
    g_object_unref(channel);  // window now owns a ref via g_object_set_data_full
  }
}

GtkWidget *find_gl_area(GtkWidget *widget);

#ifdef HAS_ARM64_XWAYLAND_FALLBACK
// On headless Raspberry Pi 5 desktops GTK can lack an EGL config for the
// window's visual (#17574). Check before Flutter realizes its GL area, or
// Dart (including --cm IPC) never starts. GDK caches the paint context.
static void try_xwayland_for_missing_gl_config(GtkWindow* window) {
  GtkWidget* widget = GTK_WIDGET(window);
  const char* display = g_getenv("DISPLAY");
  if (!display || !*display || g_getenv("GDK_BACKEND") ||
      !GDK_IS_WAYLAND_DISPLAY(gtk_widget_get_display(widget))) {
    return;
  }

  g_autoptr(GError) error = nullptr;
  g_autoptr(GdkGLContext) context =
      gdk_window_create_gl_context(gtk_widget_get_window(widget), &error);
  if (context || !g_error_matches(error, GDK_GL_ERROR, GDK_GL_ERROR_UNSUPPORTED_FORMAT)) {
    return;
  }

  GdkDisplay* x11 = gdk_display_open(display);
  if (x11 && GDK_IS_X11_DISPLAY(x11)) {
    gdk_display_manager_set_default_display(gdk_display_manager_get(), x11);
    gtk_window_set_screen(window, gdk_display_get_default_screen(x11));
  }
}
#endif

// Implements GApplication::activate.
static void my_application_activate(GApplication* application) {
  MyApplication* self = MY_APPLICATION(application);

  GtkWindow* window =
      GTK_WINDOW(gtk_application_window_new(GTK_APPLICATION(application)));
  gtk_window_set_decorated(window, FALSE);
  // try setting icon for rustdesk, which uses the system cache
  GtkIconTheme* theme = gtk_icon_theme_get_default();
  gint icons[4] = {256, 128, 64, 32};
  for (int i = 0; i < 4; i++) {
    GdkPixbuf* icon = gtk_icon_theme_load_icon(theme, "rustdesk", icons[i], GTK_ICON_LOOKUP_NO_SVG, NULL);
    if (icon != nullptr) {
      gtk_window_set_icon(window, icon);
    }
  }
  // Use a header bar when running in GNOME as this is the common style used
  // by applications and is the setup most users will be using (e.g. Ubuntu
  // desktop).
  // If running on X and not using GNOME then just use a traditional title bar
  // in case the window manager does more exotic layout, e.g. tiling.
  // If running on Wayland assume the header bar will work (may need changing
  // if future cases occur).
  gboolean use_header_bar = TRUE;
  GdkScreen* screen = NULL;
#ifdef GDK_WINDOWING_X11
  screen = gtk_window_get_screen(window);
  if (screen != NULL && GDK_IS_X11_SCREEN(screen)) {
    const gchar* wm_name = gdk_x11_screen_get_window_manager_name(screen);
    if (g_strcmp0(wm_name, "GNOME Shell") != 0) {
      use_header_bar = FALSE;
    }
  }
#endif
  if (use_header_bar) {
    GtkHeaderBar* header_bar = GTK_HEADER_BAR(gtk_header_bar_new());
    gtk_widget_show(GTK_WIDGET(header_bar));
    gtk_header_bar_set_title(header_bar, "rustdesk");
    gtk_header_bar_set_show_close_button(header_bar, TRUE);
    gtk_window_set_titlebar(window, GTK_WIDGET(header_bar));
  } else {
    gtk_window_set_title(window, "rustdesk");
  }

  // auto bdw = bitsdojo_window_from(window); // <--- add this line
  // bdw->setCustomFrame(true);               // <-- add this line
  int width = 800, height = 600;
  if (gIsConnectionManager) {
    width = 300;
    height = 490;
  }
  gtk_window_set_default_size(window, width, height);   // <-- comment this line
  // gtk_widget_show(GTK_WIDGET(window));
  gtk_widget_set_opacity(GTK_WIDGET(window), 0);

  g_autoptr(FlDartProject) project = fl_dart_project_new();
  fl_dart_project_set_dart_entrypoint_arguments(project, self->dart_entrypoint_arguments);

  FlView* view = fl_view_new(project);
  gtk_container_add(GTK_CONTAINER(window), GTK_WIDGET(view));

  try_set_transparent(window, gtk_window_get_screen(window), view);
  gtk_widget_show(GTK_WIDGET(window));
#ifdef HAS_ARM64_XWAYLAND_FALLBACK
  try_xwayland_for_missing_gl_config(window);
#endif
  gtk_widget_show(GTK_WIDGET(view));

  // Register callback for sub-windows created by desktop_multi_window plugin.
  // Handles both Wayland shortcuts inhibition (guarded inside) and side button
  // forwarding. Safe to call on X11-only builds - the plugin just stores the
  // callback pointer regardless of windowing system.
  desktop_multi_window_plugin_set_window_created_callback(
      (WindowCreatedCallback)on_subwindow_created);

  fl_register_plugins(FL_PLUGIN_REGISTRY(view));

  g_autoptr(FlStandardMethodCodec) codec = fl_standard_method_codec_new();
  if (gIsConnectionManager &&
      g_strcmp0(self->dart_entrypoint_arguments[0], "--cm") == 0) {
    self->cm_drop_bar_channel = fl_method_channel_new(
        fl_engine_get_binary_messenger(fl_view_get_engine(view)),
        "rustdesk/cm-drop-bar", FL_METHOD_CODEC(codec));
    fl_method_channel_set_method_call_handler(
        self->cm_drop_bar_channel, cm_drop_bar_call,
        new CmDropBar(window, self->cm_drop_bar_channel),
        [](gpointer data) { delete static_cast<CmDropBar*>(data); });
  }
  self->host_channel = fl_method_channel_new(
    fl_engine_get_binary_messenger(fl_view_get_engine(view)),
    "org.rustdesk.rustdesk/host",
    FL_METHOD_CODEC(codec));
  fl_method_channel_set_method_call_handler(
    self->host_channel,
    host_channel_call_handler,
    self,
    nullptr);

  // Forward side mouse button events (back/forward) to Dart on the main window.
  FlMethodChannel* side_channel = side_buttons_create_channel(fl_view_get_engine(view));
  side_buttons_init_for_window(window, side_channel);
  g_object_unref(side_channel);

  gtk_widget_grab_focus(GTK_WIDGET(view));
}

// Implements GApplication::local_command_line.
static gboolean my_application_local_command_line(GApplication* application, gchar*** arguments, int* exit_status) {
  MyApplication* self = MY_APPLICATION(application);
  // Strip out the first argument as it is the binary name.
  self->dart_entrypoint_arguments = g_strdupv(*arguments + 1);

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

// Implements GObject::dispose.
static void my_application_dispose(GObject* object) {
  MyApplication* self = MY_APPLICATION(object);
  g_clear_pointer(&self->dart_entrypoint_arguments, g_strfreev);
  g_clear_object(&self->host_channel);
  g_clear_object(&self->cm_drop_bar_channel);
  G_OBJECT_CLASS(my_application_parent_class)->dispose(object);
}

static void my_application_class_init(MyApplicationClass* klass) {
  G_APPLICATION_CLASS(klass)->activate = my_application_activate;
  G_APPLICATION_CLASS(klass)->local_command_line = my_application_local_command_line;
  G_OBJECT_CLASS(klass)->dispose = my_application_dispose;
}

static void my_application_init(MyApplication* self) {}

MyApplication* my_application_new() {
  return MY_APPLICATION(g_object_new(my_application_get_type(),
                                     "application-id", APPLICATION_ID,
                                     "flags", G_APPLICATION_NON_UNIQUE,
                                     nullptr));
}

void host_channel_call_handler(FlMethodChannel* channel, FlMethodCall* method_call, gpointer user_data)
{
  if (strcmp(fl_method_call_get_name(method_call), "bumpMouse") == 0) {
    FlValue *args = fl_method_call_get_args(method_call);

    FlValue *dxValue = nullptr;
    FlValue *dyValue = nullptr;

    switch (fl_value_get_type(args))
    {
      case FL_VALUE_TYPE_MAP:
      {
        dxValue = fl_value_lookup_string(args, "dx");
        dyValue = fl_value_lookup_string(args, "dy");

        break;
      }
      case FL_VALUE_TYPE_LIST:
      {
        int listSize = fl_value_get_length(args);

        dxValue = (listSize >= 1) ? fl_value_get_list_value(args, 0) : nullptr;
        dyValue = (listSize >= 2) ? fl_value_get_list_value(args, 1) : nullptr;

        break;
      }

      default: break;
    }

    int dx = 0, dy = 0;

    if (dxValue && (fl_value_get_type(dxValue) == FL_VALUE_TYPE_INT)) {
      dx = fl_value_get_int(dxValue);
    }

    if (dyValue && (fl_value_get_type(dyValue) == FL_VALUE_TYPE_INT)) {
      dy = fl_value_get_int(dyValue);
    }

    bool result = bump_mouse(dx, dy);

    FlValue *result_value = fl_value_new_bool(result);

    GError *error = nullptr;

    if (!fl_method_call_respond_success(method_call, result_value, &error)) {
      g_warning("Failed to send Flutter Platform Channel response: %s", error->message);
      g_error_free(error);
    }

    fl_value_unref(result_value);
  }
}

GtkWidget *find_gl_area(GtkWidget *widget)
{
  if (GTK_IS_GL_AREA(widget)) {
    return widget;
  }

  if (GTK_IS_CONTAINER(widget)) {
    GList *children = gtk_container_get_children(GTK_CONTAINER(widget));
    for (GList *iter = children; iter != NULL; iter = g_list_next(iter)) {
      GtkWidget *child = GTK_WIDGET(iter->data);
      GtkWidget *gl_area = find_gl_area(child);
      if (gl_area != NULL) {
        g_list_free(children);
        return gl_area;
      }
    }
    g_list_free(children);
  }

  return NULL;
}

// https://github.com/flutter/flutter/issues/152154
// Remove this workaround when flutter version is updated.
void try_set_transparent(GtkWindow* window, GdkScreen* screen, FlView* view)
{
  GtkWidget *gl_area = NULL;

  printf("Try setting transparent\n");

  gl_area = find_gl_area(GTK_WIDGET(view));
  if (gl_area != NULL) {
    gtk_gl_area_set_has_alpha(GTK_GL_AREA(gl_area), TRUE);
  }

  // Flutter >= 3.27 sets up its GtkGLArea for transparency itself (newer
  // versions do not use one), but fills the view with an opaque black
  // background unless a transparent background color is set.
  if (fl_view_set_background_color != NULL) {
    const GdkRGBA transparent = {0.0, 0.0, 0.0, 0.0};
    fl_view_set_background_color(view, &transparent);
  }

  if (screen != NULL) {
    GdkVisual *visual = NULL;
    gtk_widget_set_app_paintable(GTK_WIDGET(window), TRUE);
    visual = gdk_screen_get_rgba_visual(screen);
    if (visual != NULL && gdk_screen_is_composited(screen)) {
      gtk_widget_set_visual(GTK_WIDGET(window), visual);
    }
  }
}
