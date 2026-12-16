#include "file_drop_channel.h"

#include <flutter/method_channel.h>
#include <flutter/method_result_functions.h>
#include <flutter/plugin_registrar_windows.h>
#include <flutter/standard_method_codec.h>

#include "file_drop_target.h"

namespace {
using Value = flutter::EncodableValue;
using List = flutter::EncodableList;

// IDropTarget returns an effect synchronously. Pump this STA for the local
// engine's hit test, never for the remote peer or for file contents. A late
// probe reply cannot commit: only Drop sends that separate notification.
struct LocalEffect {
  HANDLE ready = CreateEventW(nullptr, TRUE, FALSE, nullptr);
  bool copy = false;
  ~LocalEffect() { if (ready) CloseHandle(ready); }

  bool Wait() {
    const auto deadline = GetTickCount64() + 250;
    for (;;) {
      const auto now = GetTickCount64();
      if (now >= deadline) return false;
      const DWORD status = MsgWaitForMultipleObjectsEx(1, &ready,
          static_cast<DWORD>(deadline - now), QS_ALLINPUT, MWMO_INPUTAVAILABLE);
      if (status == WAIT_OBJECT_0) return copy;
      if (status != WAIT_OBJECT_0 + 1) return false;
      MSG msg{};
      if (PeekMessageW(&msg, nullptr, 0, 0, PM_REMOVE)) {
        if (msg.message == WM_QUIT) {
          PostQuitMessage(static_cast<int>(msg.wParam));
          return false;
        }
        TranslateMessage(&msg);
        DispatchMessageW(&msg);
      }
    }
  }
};

class RemoteFileDrop final : public flutter::Plugin, public FileDropEvents {
 public:
  explicit RemoteFileDrop(flutter::PluginRegistrarWindows* registrar)
      : view_(registrar->GetView()->GetNativeWindow()),
        channel_(registrar->messenger(), "rustdesk/remote-file-drop",
                 &flutter::StandardMethodCodec::GetInstance()) {
    channel_.SetMethodCallHandler([this](const auto& call, auto result) {
      if (call.method_name() == "attach") {
        if (!target_) {
          HRESULT hr = OleInitialize(nullptr);
          if (SUCCEEDED(hr)) {
            auto* target = new FileDropTarget(view_, this);
            hr = RegisterDragDrop(view_, target);
            if (SUCCEEDED(hr)) {
              target_ = target;
            } else {
              target->Release();
              OleUninitialize();
            }
          }
          if (FAILED(hr)) {
            result->Error("register-drop-target", std::to_string(hr));
            return;
          }
        }
      } else if (call.method_name() == "effect") {
        const auto* args = call.arguments() ? std::get_if<List>(call.arguments()) : nullptr;
        if (args && args->size() == 3 && target_) {
          target_->SetEffect((*args)[0].LongValue(), (*args)[1].LongValue(),
                             std::get<bool>((*args)[2]));
        }
      } else if (call.method_name() == "detach") {
        Detach();
      } else {
        result->NotImplemented();
        return;
      }
      result->Success();
    });
  }

  ~RemoteFileDrop() override {
    // The registrar destroys this plugin after the messenger has lost its engine.
    Detach();
  }

  bool Send(const char* action, int64_t gesture, int64_t point_id, POINT client,
            const std::vector<std::string>& paths, bool need_effect) override {
    List args{Value(gesture), Value(point_id), Value(static_cast<int>(client.x)),
              Value(static_cast<int>(client.y))};
    if (!paths.empty()) {
      List files(paths.begin(), paths.end());
      args.emplace_back(std::move(files));
    }
    auto message = std::make_unique<Value>(std::move(args));
    if (!need_effect) {
      channel_.InvokeMethod(action, std::move(message));
      return false;
    }
    auto reply = std::make_shared<LocalEffect>();
    if (!reply->ready) return false;
    channel_.InvokeMethod(action, std::move(message),
        std::make_unique<flutter::MethodResultFunctions<Value>>(
            [reply](const Value* value) {
              const auto* copy = value ? std::get_if<bool>(value) : nullptr;
              reply->copy = copy && *copy;
              SetEvent(reply->ready);
            }, [reply](const auto&, const auto&, const auto*) { SetEvent(reply->ready); },
            [reply]() { SetEvent(reply->ready); }));
    return reply->Wait();
  }

 private:
  void Detach() {
    if (!target_) return;
    target_->Detach();
    RevokeDragDrop(view_);
    target_->Release();
    target_ = nullptr;
    OleUninitialize();
  }

  HWND view_;
  flutter::MethodChannel<Value> channel_;
  FileDropTarget* target_ = nullptr;
};
}  // namespace

void RegisterRemoteFileDropChannel(FlutterDesktopPluginRegistrarRef ref) {
  auto* registrar = flutter::PluginRegistrarManager::GetInstance()
      ->GetRegistrar<flutter::PluginRegistrarWindows>(ref);
  registrar->AddPlugin(std::make_unique<RemoteFileDrop>(registrar));
}
