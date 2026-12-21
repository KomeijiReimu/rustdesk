#include "cm_drop_bar.h"

#include <flutter/method_channel.h>
#include <flutter/method_result_functions.h>
#include <flutter/plugin_registrar_windows.h>
#include <flutter/standard_method_codec.h>

#include <algorithm>
#include <charconv>
#include <memory>
#include <string_view>

#include "file_drop_target.h"

namespace {
using Value = flutter::EncodableValue;
using Map = flutter::EncodableMap;
using List = flutter::EncodableList;

std::string Field(const Map& args, const char* key) {
  const auto it = args.find(Value(key));
  const auto* text = it == args.end() ? nullptr : std::get_if<std::string>(&it->second);
  return text ? *text : std::string();
}

std::wstring Wide(const std::string& text) {
  if (text.empty() || text.size() > 32767 || text.find('\0') != std::string::npos) return {};
  const int length = static_cast<int>(text.size());
  std::wstring wide(text.size(), L'\0');
  const int written = MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS,
                                         text.data(), length, wide.data(), length);
  wide.resize(written);
  return wide;
}

bool IsLocalPath(const std::string& path) {
  if (path.size() < 3 || path[1] != ':' || path[2] != '\\' ||
      path.find(':', 2) != std::string::npos ||
      !((path[0] >= 'A' && path[0] <= 'Z') || (path[0] >= 'a' && path[0] <= 'z'))) {
    return false;
  }
  const auto wide = Wide(path);
  if (wide.empty()) return false;
  const UINT type = GetDriveTypeW(wide.substr(0, 3).c_str());
  return (type == DRIVE_FIXED || type == DRIVE_REMOVABLE || type == DRIVE_CDROM ||
          type == DRIVE_RAMDISK) && GetFileAttributesW(wide.c_str()) != INVALID_FILE_ATTRIBUTES;
}

class CmDropBar final : public flutter::Plugin, private FileDropEvents {
 public:
  explicit CmDropBar(flutter::PluginRegistrarWindows* registrar)
      : channel_(registrar->messenger(), "rustdesk/cm-drop-bar",
                 &flutter::StandardMethodCodec::GetInstance()) {
    channel_.SetMethodCallHandler([this](const auto& call, auto result) {
      const auto* args = call.arguments();
      bool ok = false;
      if (call.method_name() == "show" && args) {
        const auto* map = std::get_if<Map>(args);
        ok = map && Show(*map);
      } else if (call.method_name() == "hide" && args) {
        const auto* token = std::get_if<std::string>(args);
        ok = token && token_ && *token == *token_ && Close();
      }
      result->Success(Value(ok));
    });
  }

  ~CmDropBar() override {
    Close();
    if (ole_initialized_) OleUninitialize();
  }

 private:
  int Scale(int dip) const { return MulDiv(dip, dpi_, 96); }

  bool Show(const Map& args) {
    if (window_ && !finished_) return false;
    const auto token = Field(args, "token");
    if (token.empty() || token.front() == '0' || token.size() > 20) return false;
    uint64_t id = 0;
    const auto end = token.data() + token.size();
    const auto parsed = std::from_chars(token.data(), end, id);
    if (parsed.ec != std::errc{} || parsed.ptr != end || !id) return false;
    if (window_ && !Close()) return false;
    label_ = Wide(Field(args, "label"));
    cancel_ = Wide(Field(args, "cancel"));
    if (label_.empty() || cancel_.empty()) return false;

    POINT cursor{};
    if (!GetCursorPos(&cursor)) return false;
    const HMONITOR monitor = MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST);
    MONITORINFO info{};
    info.cbSize = sizeof(info);
    if (!GetMonitorInfoW(monitor, &info)) return false;
    dpi_ = static_cast<int>(FlutterDesktopGetDpiForMonitor(monitor));
    const RECT& work = info.rcWork;
    const int width = std::min<int>(Scale(360), work.right - work.left);
    const int x = work.left + (work.right - work.left - width) / 2;
    const int y = work.top + Scale(16);

    if (!ole_initialized_) {
      if (FAILED(OleInitialize(nullptr))) return false;
      ole_initialized_ = true;
    }
    static const ATOM window_class = [] {
      WNDCLASSW wc{};
      wc.lpfnWndProc = WindowProc;
      wc.hInstance = GetModuleHandleW(nullptr);
      wc.hCursor = LoadCursorW(nullptr, IDC_ARROW);
      wc.lpszClassName = L"RustDeskCmDropBar";
      return RegisterClassW(&wc);
    }();
    if (!window_class) return false;
    window_ = CreateWindowExW(WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
        MAKEINTATOM(window_class), label_.c_str(), WS_POPUP, x, y, width, Scale(64),
        nullptr, nullptr, GetModuleHandleW(nullptr), this);
    if (!window_) return false;

    // A fresh OLE target per token keeps late callbacks on a detached object.
    auto* target = new FileDropTarget(window_, this);
    if (FAILED(RegisterDragDrop(window_, target))) {
      target->Release();
      Close();
      return false;
    }
    target_ = target;
    if (!SetWindowPos(window_, HWND_TOPMOST, x, y, width, Scale(64),
                      SWP_NOACTIVATE | SWP_SHOWWINDOW)) {
      Close();
      return false;
    }
    token_ = std::make_shared<const std::string>(token);
    finished_ = false;
    return true;
  }

  bool Close() {
    token_.reset();
    finished_ = false;
    paths_.clear();
    bool ok = true;
    if (target_) {
      target_->Detach();
      ok = SUCCEEDED(RevokeDragDrop(window_));
      target_->Release();
      target_ = nullptr;
    }
    if (window_) {
      SetWindowLongPtrW(window_, GWLP_USERDATA, 0);
      if (!DestroyWindow(window_)) ok = false;
      window_ = nullptr;
    }
    return ok;
  }

  void Finish(bool drop) {
    if (!token_ || finished_) return;
    // Timestamp the OLE callback, not the later Flutter/IPC delivery.
    const auto dropped_at = GetTickCount64();
    finished_ = true;
    const std::weak_ptr<const std::string> pending = token_;
    SetWindowPos(window_, nullptr, 0, 0, 0, 0, SWP_HIDEWINDOW | SWP_NOACTIVATE |
                 SWP_NOSIZE | SWP_NOMOVE | SWP_NOZORDER);
    if (pending.expired()) return;
    // Only the current offer owns the token. Hide and engine teardown both
    // invalidate this callback, even if a subsequent show reuses its value.
    auto cancel = [this, pending] {
      if (const auto token = pending.lock()) {
        channel_.InvokeMethod("cancel", std::make_unique<Value>(*token));
      }
    };
    if (!drop) {
      cancel();
      return;
    }
    Map args{{Value("token"), Value(*token_)}, {Value("paths"), Value(std::move(paths_))},
             {Value("droppedAt"), Value(std::to_string(dropped_at))}};
    channel_.InvokeMethod("drop", std::make_unique<Value>(std::move(args)),
        std::make_unique<flutter::MethodResultFunctions<Value>>(
            [cancel](const Value* value) {
              const auto* accepted = value ? std::get_if<bool>(value) : nullptr;
              if (!accepted || !*accepted) cancel();
            }, [cancel](const auto&, const auto&, const auto*) { cancel(); }, cancel));
  }

  // FileDropTarget reads only OLE CF_HDROP on entry; commit is emitted only
  // from IDropTarget::Drop after a final hit test. Never offer a move effect.
  bool Send(const char* action, int64_t, int64_t, POINT client,
            const std::vector<std::string>& paths, bool) override {
    if (!token_ || finished_) return false;
    const std::string_view event(action);
    if (event == "leave") {
      // Leaving the hit area is not cancelling the explicit request. Never
      // reuse this selection if a different object is dragged back in.
      paths_.clear();
      return false;
    }
    if (event == "enter") {
      paths_.clear();
      if (paths.empty() || !std::all_of(paths.begin(), paths.end(), IsLocalPath)) return false;
      paths_ = List(paths.begin(), paths.end());
    }
    RECT bounds{};
    const RECT cancel = CancelRect();
    if (paths_.empty() || !GetClientRect(window_, &bounds) ||
        !PtInRect(&bounds, client) || PtInRect(&cancel, client)) return false;
    if (event == "commit") Finish(true);
    return true;
  }

  RECT CancelRect() const {
    RECT rect{};
    GetClientRect(window_, &rect);
    InflateRect(&rect, -Scale(12), -Scale(14));
    rect.left = rect.right - Scale(88);
    return rect;
  }

  void Paint() const {
    PAINTSTRUCT ps{};
    HDC dc = BeginPaint(window_, &ps);
    RECT bounds{};
    GetClientRect(window_, &bounds);
    FillRect(dc, &bounds, GetSysColorBrush(COLOR_WINDOW));
    FrameRect(dc, &bounds, GetSysColorBrush(COLOR_HIGHLIGHT));
    HFONT font = CreateFontW(-Scale(15), 0, 0, 0, FW_MEDIUM, FALSE, FALSE, FALSE,
        DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY,
        DEFAULT_PITCH, L"Segoe UI");
    HGDIOBJ previous = SelectObject(dc, font);
    SetBkMode(dc, TRANSPARENT);
    SetTextColor(dc, GetSysColor(COLOR_WINDOWTEXT));
    RECT button = CancelRect();
    RECT text{Scale(12), Scale(4), button.left - Scale(12), bounds.bottom - Scale(4)};
    constexpr UINT flags = DT_CENTER | DT_WORDBREAK | DT_NOPREFIX | DT_END_ELLIPSIS;
    RECT measure = text;
    const int height = DrawTextW(dc, label_.c_str(), -1, &measure, flags | DT_CALCRECT);
    text.top = std::max<LONG>(text.top, (bounds.bottom - height) / 2);
    DrawTextW(dc, label_.c_str(), -1, &text, flags);
    DrawFrameControl(dc, &button, DFC_BUTTON, DFCS_BUTTONPUSH);
    SetTextColor(dc, GetSysColor(COLOR_BTNTEXT));
    InflateRect(&button, -Scale(4), 0);
    DrawTextW(dc, cancel_.c_str(), -1, &button,
              DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS);
    SelectObject(dc, previous);
    DeleteObject(font);
    EndPaint(window_, &ps);
  }

  static LRESULT CALLBACK WindowProc(HWND hwnd, UINT message, WPARAM wp, LPARAM lp) {
    if (message == WM_NCCREATE) {
      const auto* create = reinterpret_cast<const CREATESTRUCTW*>(lp);
      SetWindowLongPtrW(hwnd, GWLP_USERDATA, reinterpret_cast<LONG_PTR>(create->lpCreateParams));
    }
    auto* bar = reinterpret_cast<CmDropBar*>(GetWindowLongPtrW(hwnd, GWLP_USERDATA));
    if (!bar || !bar->window_) return DefWindowProcW(hwnd, message, wp, lp);
    switch (message) {
      case WM_MOUSEACTIVATE:
        return MA_NOACTIVATE;
      case WM_ACTIVATE:
        if (LOWORD(wp) == WA_INACTIVE) bar->Finish(false);
        return 0;
      case WM_ACTIVATEAPP:
        // Switching from the CM to Explorer to start a drag is normal.
        if (!wp && !bar->paths_.empty()) bar->Finish(false);
        break;
      case WM_PAINT:
        bar->Paint();
        return 0;
      case WM_DPICHANGED: {
        bar->dpi_ = HIWORD(wp);
        const auto* rect = reinterpret_cast<const RECT*>(lp);
        SetWindowPos(hwnd, nullptr, rect->left, rect->top, rect->right - rect->left,
                     rect->bottom - rect->top, SWP_NOACTIVATE | SWP_NOZORDER);
        InvalidateRect(hwnd, nullptr, FALSE);
        return 0;
      }
      case WM_LBUTTONDOWN: {
        const RECT button = bar->CancelRect();
        if (PtInRect(&button, POINT{LOWORD(lp), HIWORD(lp)})) bar->Finish(false);
        return 0;
      }
      case WM_CLOSE:
      case WM_CANCELMODE:
      case WM_KILLFOCUS:
        bar->Finish(false);
        return 0;
    }
    return DefWindowProcW(hwnd, message, wp, lp);
  }

  flutter::MethodChannel<Value> channel_;
  HWND window_ = nullptr;
  FileDropTarget* target_ = nullptr;
  bool ole_initialized_ = false;
  bool finished_ = false;
  int dpi_ = 96;
  std::wstring label_;
  std::wstring cancel_;
  std::shared_ptr<const std::string> token_;
  List paths_;
};
}  // namespace

void RegisterCmDropBar(FlutterDesktopPluginRegistrarRef ref) {
  auto* registrar = flutter::PluginRegistrarManager::GetInstance()
      ->GetRegistrar<flutter::PluginRegistrarWindows>(ref);
  registrar->AddPlugin(std::make_unique<CmDropBar>(registrar));
}
