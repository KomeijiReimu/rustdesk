#include <memory>
#include <gtk/gtk.h>
#include <gdk/gdkx.h>
#include "flutter_fake.hpp"

#include "cm.inc"

static constexpr char token[] = "18446744073709551614";
static const char* sample;
static bool text, reenter, over, left, again;
static unsigned starts, drops;
static gint64 before_drop, after_drop;
static GtkWidget* owner;
static CmDropBar* bar;
static gint owner_x, owner_y;

static void check_owner() {
  g_assert_true(gtk_widget_get_mapped(owner));
  gint x, y;
  gdk_window_get_origin(gtk_widget_get_window(owner), &x, &y);
  g_assert_cmpint(x, ==, owner_x);
  g_assert_cmpint(y, ==, owner_y);
}

static void mark(const char* file) {
  g_assert_true(g_file_set_contents(file, "", 0, nullptr));
}

// Observe GDK events before normal GTK dispatch, including unsupported drags
// that GTK_DEST_DEFAULT_MOTION may discard before emitting widget signals.
static void dispatch(GdkEvent* event, gpointer) {
  bool drop = false;
  if (bar->window && event->any.window == gtk_widget_get_window(bar->window) &&
      (event->type == GDK_DRAG_MOTION || event->type == GDK_DRAG_LEAVE ||
       event->type == GDK_DROP_START)) {
    check_owner();
    g_assert_true(gdk_drag_context_get_protocol(event->dnd.context) == GDK_DRAG_PROTO_XDND);
    if (event->type == GDK_DRAG_MOTION) {
      if (!over) {
        over = true;
        mark("over");
      } else if (left && !again) {
        again = true;
        mark("over-again");
      }
    } else if (event->type == GDK_DRAG_LEAVE && over && !left) {
      left = true;
      mark("left");
    } else if (event->type == GDK_DROP_START) {
      drop = true;
      ++starts;
      before_drop = g_get_monotonic_time() / 1000;
    }
  }
  gtk_main_do_event(event);
  if (drop) after_drop = g_get_monotonic_time() / 1000;
}

static void fl_method_channel_invoke_method(FlMethodChannel* channel, const char* method,
                                           FlValue* args, GCancellable* cancellable,
                                           GAsyncReadyCallback callback, gpointer data) {
  g_print("channel: %s\n", method);
  g_assert_cmpstr(method, ==, "drop");  // No spurious cancel on leave or destroy.
  g_assert_false(text);
  ++drops;
  g_assert_cmpuint(drops, ==, 1);
  g_assert_null(bar->window);
  check_owner();
  g_assert_true(args->type == FL_VALUE_TYPE_MAP);
  g_assert_cmpstr(cm_bar_string(args->fields.at("token")), ==, token);
  auto* paths = args->fields.at("paths");
  g_assert_true(paths->type == FL_VALUE_TYPE_LIST);
  g_assert_cmpuint(paths->list.size(), ==, 1);
  g_assert_cmpstr(cm_bar_string(paths->list.front()), ==, sample);
  const char* timestamp = cm_bar_string(args->fields.at("droppedAt"));
  const gint64 when = g_ascii_strtoll(timestamp, nullptr, 10);
  g_assert_true(std::to_string(when) == timestamp);
  g_assert_cmpuint(starts, ==, 1);
  g_assert_cmpint(when, >=, before_drop);
  g_assert_cmpint(when, <=, after_drop);
  const gint64 lag = g_get_monotonic_time() / 1000 - when;
  g_assert_cmpint(lag, >=, 150);
  g_print("token=%s droppedAt=%s selection lag=%" G_GINT64_FORMAT "ms\n", token, timestamp, lag);
  g_assert_true(callback != nullptr && data != nullptr);
  GTask* reply = g_task_new(channel, cancellable, callback, data);
  g_task_return_boolean(reply, TRUE);
  g_object_unref(reply);
}

static gboolean finished(gpointer) {
  check_owner();
  if (!g_file_test("finish", G_FILE_TEST_EXISTS)) return G_SOURCE_CONTINUE;
  gtk_main_quit();
  return G_SOURCE_REMOVE;
}

int main(int argc, char** argv) {
  gtk_init(&argc, &argv);
  g_assert_cmpint(argc, ==, 3);
  text = g_str_equal(argv[1], "text");
  reenter = g_str_equal(argv[1], "reenter");
  sample = argv[2];
  owner = gtk_window_new(GTK_WINDOW_TOPLEVEL);
  gtk_window_set_decorated(GTK_WINDOW(owner), FALSE);
  gtk_window_set_default_size(GTK_WINDOW(owner), 240, 170);
  gtk_window_move(GTK_WINDOW(owner), 690, 450);
  gtk_widget_show_all(owner);
  GdkDisplay* display = gtk_widget_get_display(owner);
  g_assert_true(GDK_IS_X11_DISPLAY(display));
  gdk_display_sync(display);
  gdk_window_get_origin(gtk_widget_get_window(owner), &owner_x, &owner_y);
  auto* channel = G_OBJECT(g_object_new(G_TYPE_OBJECT, nullptr));
  CmDropBar receiver(GTK_WINDOW(owner), channel);
  bar = &receiver;
  g_assert_true(bar->Show(token, "Drop files", "Cancel"));
  check_owner();
  gdk_event_handler_set(dispatch, nullptr, nullptr);
  GdkWindow* window = gtk_widget_get_window(bar->window);
  gint x, y;
  gdk_window_get_origin(window, &x, &y);
  // Aim over the label, away from the cancel button.
  auto point = std::to_string(x + gdk_window_get_width(window) / 3) + " " +
               std::to_string(y + gdk_window_get_height(window) / 2);
  g_assert_true(g_file_set_contents("target-ready", point.c_str(), -1, nullptr));
  g_timeout_add(25, finished, nullptr);
  gtk_main();
  g_print("target: over=%d left=%d again=%d starts=%u drops=%u replies=%u CM=(%d,%d)\n",
          over, left, again, starts, drops, replies, owner_x, owner_y);
  g_assert_true(over && (!reenter || (left && again)));
  g_assert_cmpuint(starts, ==, text ? 0 : 1);
  g_assert_cmpuint(drops, ==, text ? 0 : 1);
  g_assert_cmpuint(replies, ==, drops);
  g_assert_true((bar->window != nullptr) == text);
  g_assert_true(!bar->pending);
  g_assert_true(bar->Hide(token));
  check_owner();
  gtk_widget_destroy(owner);
  g_object_unref(channel);
}
