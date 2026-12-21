#include <gtk/gtk.h>

static bool text;
static const char* sample;
static unsigned begins, requests, failures, ends;

static void begin(GtkWidget*, GdkDragContext*, gpointer) {
  ++begins;
  g_assert_true(g_file_set_contents("drag-begin", "", 0, nullptr));
}

static void provide(GtkWidget*, GdkDragContext*, GtkSelectionData* data,
                    guint, guint, gpointer) {
  ++requests;
  if (text) {
    // A path offered as text must not be requested as a URI list.
    gtk_selection_data_set_text(data, sample, -1);
    return;
  }
  gchar* uri = g_filename_to_uri(sample, nullptr, nullptr);
  g_assert_nonnull(uri);
  gchar* uris[] = {uri, nullptr};
  // Delay only the other process's selection response, not the target loop.
  g_usleep(200 * 1000);
  g_assert_true(gtk_selection_data_set_uris(data, uris));
  g_free(uri);
}

static gboolean failed(GtkWidget*, GdkDragContext*, GtkDragResult reason, gpointer) {
  ++failures;
  g_print("drag-failed reason=%d\n", static_cast<int>(reason));
  return TRUE;  // Suppress the snap-back animation, not the failure count.
}

static void end(GtkWidget*, GdkDragContext*, gpointer) {
  ++ends;
  gtk_main_quit();
}

int main(int argc, char** argv) {
  gtk_init(&argc, &argv);
  g_assert_cmpint(argc, ==, 3);
  text = g_str_equal(argv[1], "text");
  sample = argv[2];
  GtkWidget* window = gtk_window_new(GTK_WINDOW_TOPLEVEL);
  gtk_window_set_decorated(GTK_WINDOW(window), FALSE);
  gtk_window_set_default_size(GTK_WINDOW(window), 240, 150);
  gtk_window_move(GTK_WINDOW(window), 64, 400);
  GtkWidget* box = gtk_event_box_new();
  gtk_container_add(GTK_CONTAINER(window), box);
  gchar plain[] = "text/plain", files[] = "text/uri-list";
  GtkTargetEntry offer{text ? plain : files, 0, 0};
  gtk_drag_source_set(box, GDK_BUTTON1_MASK, &offer, 1, GDK_ACTION_COPY);
  g_signal_connect(box, "drag-begin", G_CALLBACK(begin), nullptr);
  g_signal_connect(box, "drag-data-get", G_CALLBACK(provide), nullptr);
  g_signal_connect(box, "drag-failed", G_CALLBACK(failed), nullptr);
  g_signal_connect(box, "drag-end", G_CALLBACK(end), nullptr);
  gtk_widget_show_all(window);
  gdk_display_sync(gtk_widget_get_display(window));
  g_assert_true(g_file_set_contents("source-ready", "", 0, nullptr));
  gtk_main();
  g_print("source: begins=%u requests=%u failures=%u ends=%u\n",
          begins, requests, failures, ends);
  g_assert_cmpuint(begins, ==, 1);
  g_assert_cmpuint(ends, ==, 1);
  g_assert_cmpuint(requests, ==, text ? 0 : 1);
  g_assert_cmpuint(failures, ==, text ? 1 : 0);
  gtk_widget_destroy(window);
}
