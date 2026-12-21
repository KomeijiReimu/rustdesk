#pragma once

// In-memory boundary only. All window, OLE, drag target and file APIs are real.
#include <windows.h>
#include <shellscalingapi.h>

#include <functional>
#include <map>
#include <memory>
#include <string>
#include <utility>
#include <variant>
#include <vector>

inline UINT FlutterDesktopGetDpiForMonitor(HMONITOR monitor) {
  UINT x = 0, y = 0;
  return SUCCEEDED(GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &x, &y)) ? x : 0;
}

namespace flutter {
struct EncodableValue;
using EncodableMap = std::map<EncodableValue, EncodableValue>;
using EncodableList = std::vector<EncodableValue>;
using Payload = std::variant<bool, std::string, EncodableMap, EncodableList>;
struct EncodableValue : Payload {
  using Payload::Payload;
  EncodableValue(const char* text) : Payload(std::string(text)) {}
  bool operator<(const EncodableValue& other) const {
    return std::get<std::string>(*this) < std::get<std::string>(other);
  }
};

struct StandardMethodCodec {
  static const StandardMethodCodec& GetInstance() {
    static StandardMethodCodec codec;
    return codec;
  }
};

template <typename T>
struct MethodResultFunctions {
  using SuccessFn = std::function<void(const T*)>;
  using ErrorFn = std::function<void(const std::string&, const std::string&, const T*)>;
  explicit MethodResultFunctions(SuccessFn success, ErrorFn = {}, std::function<void()> = {})
      : callback(std::move(success)) {}
  void Success(const T& value) { callback(&value); }
  SuccessFn callback;
};

struct Call {
  std::string name;
  EncodableValue value;
  const std::string& method_name() const { return name; }
  const EncodableValue* arguments() const { return &value; }
};

using Reply = std::unique_ptr<MethodResultFunctions<EncodableValue>>;
struct Messenger {
  std::string channel;
  std::function<void(const Call&, Reply)> handle;
  std::vector<Call> sent;
  Reply pending;
};

template <typename T>
struct MethodChannel {
  MethodChannel(Messenger* bus, const char* name, const StandardMethodCodec*) : bus_(bus) {
    bus_->channel = name;
  }
  void SetMethodCallHandler(std::function<void(const Call&, Reply)> handler) {
    bus_->handle = std::move(handler);
  }
  void InvokeMethod(const char* name, std::unique_ptr<T> args, Reply reply = nullptr) {
    bus_->sent.push_back({name, std::move(*args)});
    if (reply) bus_->pending = std::move(reply);
  }
  Messenger* bus_;
};

struct Plugin { virtual ~Plugin() = default; };
struct PluginRegistrarWindows {
  Messenger bus;
  std::unique_ptr<Plugin> plugin;
  Messenger* messenger() { return &bus; }
  void AddPlugin(std::unique_ptr<Plugin> value) { plugin = std::move(value); }
};
struct PluginRegistrarManager {
  static PluginRegistrarManager* GetInstance() {
    static PluginRegistrarManager manager;
    return &manager;
  }
  template <typename T> T* GetRegistrar(T* registrar) { return registrar; }
};
}  // namespace flutter

using FlutterDesktopPluginRegistrarRef = flutter::PluginRegistrarWindows*;
