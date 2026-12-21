#pragma once

#include <gio/gio.h>
#include <map>
#include <string>
#include <vector>

// Only the Flutter boundary is replaced. Keep take/ref ownership and reply
// asynchronously so production CmFileDrop::Reply and gtk_drag_finish both run.
enum FlValueType { FL_VALUE_TYPE_STRING, FL_VALUE_TYPE_LIST, FL_VALUE_TYPE_MAP,
                   FL_VALUE_TYPE_BOOL };
struct FlValue {
  explicit FlValue(FlValueType type) : type(type) {}
  FlValueType type;
  unsigned refs = 1;
  std::string str;
  bool boolean = false;
  std::vector<FlValue*> list;
  std::map<std::string, FlValue*> fields;
};

static FlValue* fl_value_ref(FlValue* v) {
  ++v->refs;
  return v;
}
static void fl_value_unref(FlValue* v) {
  if (--v->refs) return;
  for (auto* item : v->list) fl_value_unref(item);
  for (auto& field : v->fields) fl_value_unref(field.second);
  delete v;
}
G_DEFINE_AUTOPTR_CLEANUP_FUNC(FlValue, fl_value_unref);

static FlValueType fl_value_get_type(FlValue* v) { return v->type; }
static const char* fl_value_get_string(FlValue* v) { return v->str.c_str(); }
static bool fl_value_get_bool(FlValue* v) { return v->boolean; }
static FlValue* fl_value_new_string(const char* s) {
  auto* v = new FlValue(FL_VALUE_TYPE_STRING);
  v->str = s;
  return v;
}
static FlValue* fl_value_new_list() { return new FlValue(FL_VALUE_TYPE_LIST); }
static FlValue* fl_value_new_map() { return new FlValue(FL_VALUE_TYPE_MAP); }
static void fl_value_append_take(FlValue* v, FlValue* item) {
  g_assert_true(v->type == FL_VALUE_TYPE_LIST);
  v->list.push_back(item);
}
static void fl_value_set_string_take(FlValue* v, const char* name, FlValue* item) {
  g_assert_true(v->type == FL_VALUE_TYPE_MAP);
  g_assert_true(v->fields.emplace(name, item).second);
}

using FlMethodChannel = GObject;
#define FL_METHOD_CHANNEL(source) (source)
struct FlMethodResponse { FlValue result{FL_VALUE_TYPE_BOOL}; };
static void free_response(FlMethodResponse* response) { delete response; }
G_DEFINE_AUTOPTR_CLEANUP_FUNC(FlMethodResponse, free_response);
#define FL_IS_METHOD_SUCCESS_RESPONSE(response) ((response) != nullptr)
#define FL_METHOD_SUCCESS_RESPONSE(response) (response)
static FlValue* fl_method_success_response_get_result(FlMethodResponse* response) {
  return &response->result;
}
static unsigned replies;
static FlMethodResponse* fl_method_channel_invoke_method_finish(
    FlMethodChannel* channel, GAsyncResult* result, GError** error) {
  g_assert_true(g_task_is_valid(result, channel));
  ++replies;
  auto* response = new FlMethodResponse;
  response->result.boolean = g_task_propagate_boolean(G_TASK(result), error);
  return response;
}
static void fl_method_channel_invoke_method(FlMethodChannel*, const char*, FlValue*,
                                            GCancellable*, GAsyncReadyCallback, gpointer);
