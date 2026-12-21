#include "cm_drop_bar.h"
#include "text_only.hpp"

#include <shlobj.h>
#include <wrl/client.h>

#include <charconv>
#include <cstdio>
#include <cstdlib>
#include <filesystem>

using Microsoft::WRL::ComPtr;
using Value = flutter::EncodableValue;
using Map = flutter::EncodableMap;
using List = flutter::EncodableList;

#define CHECK(expr) do { if (!(expr)) { \
  std::fprintf(stderr, "FAIL line %d: %s\n", __LINE__, #expr); std::exit(1); \
} } while (false)

namespace {
bool Call(flutter::Messenger& bus, const char* name, const Value& value) {
  bool replied = false, ok = false;
  bus.handle({name, value}, std::make_unique<flutter::MethodResultFunctions<Value>>(
      [&](const Value* result) {
        CHECK(!replied && result && std::holds_alternative<bool>(*result));
        replied = true;
        ok = std::get<bool>(*result);
      }));
  CHECK(replied);
  return ok;
}

HWND Bar() {
  HWND found = nullptr;
  CHECK(EnumThreadWindows(GetCurrentThreadId(), [](HWND hwnd, LPARAM out) -> BOOL {
    wchar_t name[128]{};
    if (GetClassNameW(hwnd, name, 128) && !wcscmp(name, L"RustDeskCmDropBar")) {
      auto& result = *reinterpret_cast<HWND*>(out);
      CHECK(!result);
      result = hwnd;
    }
    return TRUE;
  }, reinterpret_cast<LPARAM>(&found)));
  return found;
}

ComPtr<IDropTarget> Target(HWND bar) {
  // Windows 2022 exposes the registered interface on the owning HWND. Never
  // inspect a foreign window or substitute a target if the property is absent.
  CHECK(GetWindowThreadProcessId(bar, nullptr) == GetCurrentThreadId());
  auto* object = static_cast<IUnknown*>(GetPropW(bar, L"OleDropTargetInterface"));
  CHECK(object);
  ComPtr<IDropTarget> target;
  CHECK(SUCCEEDED(object->QueryInterface(IID_PPV_ARGS(target.GetAddressOf()))));
  return target;
}

ComPtr<IDataObject> FileData(const wchar_t* path) {
  ComPtr<IShellItem> item;
  CHECK(SUCCEEDED(SHCreateItemFromParsingName(path, nullptr, IID_PPV_ARGS(item.GetAddressOf()))));
  ComPtr<IDataObject> data;
  CHECK(SUCCEEDED(item->BindToHandler(nullptr, BHID_DataObject, IID_PPV_ARGS(data.GetAddressOf()))));
  FORMATETC files{CF_HDROP, nullptr, DVASPECT_CONTENT, -1, TYMED_HGLOBAL};
  CHECK(data->QueryGetData(&files) == S_OK);
  return data;
}

ComPtr<IDataObject> TextData(const wchar_t* path) {
  ComPtr<IDataObject> data;
  data.Attach(new TextOnly(path));
  FORMATETC text{CF_UNICODETEXT, nullptr, DVASPECT_CONTENT, -1, TYMED_HGLOBAL};
  CHECK(data->QueryGetData(&text) == S_OK);
  STGMEDIUM storage{};
  CHECK(data->GetData(&text, &storage) == S_OK && storage.tymed == TYMED_HGLOBAL);
  const auto* contents = static_cast<const wchar_t*>(GlobalLock(storage.hGlobal));
  CHECK(contents && wcscmp(contents, path) == 0);
  GlobalUnlock(storage.hGlobal);
  ReleaseStgMedium(&storage);
  FORMATETC files{CF_HDROP, nullptr, DVASPECT_CONTENT, -1, TYMED_HGLOBAL};
  CHECK(data->QueryGetData(&files) == DV_E_FORMATETC);
  CHECK(data->GetData(&files, &storage) == DV_E_FORMATETC);
  return data;
}

void Run(const wchar_t* path, const wchar_t* previous) {
  auto file = FileData(path);
  auto left = FileData(previous);
  auto text = TextData(path);
  flutter::PluginRegistrarWindows registrar;
  RegisterCmDropBar(&registrar);
  auto& bus = registrar.bus;
  CHECK(bus.channel == "rustdesk/cm-drop-bar" && bus.handle);

  HWND cm = CreateWindowExW(0, L"STATIC", L"QA CM", WS_OVERLAPPEDWINDOW,
      60, 150, 400, 260, nullptr, nullptr, GetModuleHandleW(nullptr), nullptr);
  CHECK(cm);
  ShowWindow(cm, SW_SHOW);
  SetActiveWindow(cm);
  SetFocus(cm);
  CHECK(GetActiveWindow() == cm && GetFocus() == cm);
  const HWND foreground = GetForegroundWindow();
  const LONG_PTR style = GetWindowLongPtrW(cm, GWL_EXSTYLE);
  RECT before{};
  CHECK(GetWindowRect(cm, &before));
  auto unchanged = [&] {
    RECT after{};
    CHECK(GetWindowRect(cm, &after) && EqualRect(&before, &after));
    CHECK(GetWindowLongPtrW(cm, GWL_EXSTYLE) == style && IsWindowVisible(cm));
    CHECK(GetActiveWindow() == cm && GetFocus() == cm && GetForegroundWindow() == foreground);
  };
  auto show = [&](const std::string& token) {
    CHECK(!Bar());
    CHECK(Call(bus, "show", Map{{"token", token}, {"label", "Drop files here"}, {"cancel", "Cancel"}}));
    HWND bar = Bar();
    CHECK(bar && bar != cm && IsWindowVisible(bar) && !GetWindow(bar, GW_OWNER));
    CHECK(GetWindowLongPtrW(bar, GWL_EXSTYLE) & WS_EX_NOACTIVATE);
    UpdateWindow(bar);
    unchanged();
    return bar;
  };
  auto hide = [&](const std::string& token) {
    CHECK(Call(bus, "hide", token) && !Bar());
    unchanged();
  };
  auto center = [](HWND hwnd) {
    RECT r{};
    CHECK(GetWindowRect(hwnd, &r) && !IsRectEmpty(&r));
    return POINTL{(r.left + r.right) / 2, (r.top + r.bottom) / 2};
  };
  auto enter = [](IDropTarget* target, IDataObject* data, POINTL point, DWORD expected) {
    DWORD effect = DROPEFFECT_COPY | DROPEFFECT_MOVE;
    CHECK(target->DragEnter(data, MK_LBUTTON, point, &effect) == S_OK && effect == expected);
  };
  auto drop = [&bus](IDropTarget* target, IDataObject* data, POINTL point, DWORD expected) {
    DWORD effect = DROPEFFECT_COPY | DROPEFFECT_MOVE;
    const auto start = GetTickCount64();
    const HRESULT hr = target->Drop(data, 0, point, &effect);
    const auto end = GetTickCount64();
    CHECK(hr == S_OK && effect == expected);
    if (expected == DROPEFFECT_COPY) {
      CHECK(bus.sent.size() == 1 && bus.sent.front().name == "drop");
      const auto& payload = std::get<Map>(bus.sent.front().value);
      const auto field = payload.find("droppedAt");
      CHECK(field != payload.end() && std::holds_alternative<std::string>(field->second));
      const auto& stamp = std::get<std::string>(field->second);
      ULONGLONG ticks = 0;
      const auto last = stamp.data() + stamp.size();
      const auto parsed = std::from_chars(stamp.data(), last, ticks, 10);
      CHECK(parsed.ec == std::errc{} && parsed.ptr == last);
      CHECK(ticks != 0 && start <= ticks && ticks <= end);
    }
  };

  HWND first = show("1");
  auto stale = Target(first);
  const auto point = center(first);
  enter(stale.Get(), file.Get(), point, DROPEFFECT_COPY);
  hide("1");
  const std::string token = "18446744073709551615";
  HWND bar = show(token);
  CHECK(!Call(bus, "hide", "1") && Bar() == bar && IsWindowVisible(bar));
  drop(stale.Get(), file.Get(), point, DROPEFFECT_NONE);
  auto target = Target(bar);
  enter(target.Get(), left.Get(), center(bar), DROPEFFECT_COPY);
  CHECK(target->DragLeave() == S_OK);
  CHECK(bus.sent.empty() && Bar() == bar && IsWindowVisible(bar));
  enter(target.Get(), text.Get(), center(bar), DROPEFFECT_NONE);
  drop(target.Get(), text.Get(), center(bar), DROPEFFECT_NONE);
  CHECK(bus.sent.empty() && IsWindowVisible(bar));
  std::puts("PASS independent HWND, unchanged CM/focus/foreground, stale hide/drop, leave then text rejected");

  const auto hit = center(bar);
  enter(target.Get(), file.Get(), hit, DROPEFFECT_COPY);
  CHECK(bus.sent.empty());
  drop(target.Get(), file.Get(), hit, DROPEFFECT_COPY);
  drop(target.Get(), file.Get(), hit, DROPEFFECT_NONE);
  CHECK(!IsWindowVisible(bar) && bus.sent.size() == 1 && bus.sent.front().name == "drop");
  const auto& args = std::get<Map>(bus.sent.front().value);
  CHECK(std::get<std::string>(args.at("token")) == token);
  const auto& paths = std::get<List>(args.at("paths"));
  CHECK(paths.size() == 1 && std::get<std::string>(paths.front()) == std::filesystem::path(path).u8string());
  CHECK(bus.pending);
  hide(token);
  bus.sent.clear();
  bar = show(token);
  bus.pending->Success(false);
  bus.pending.reset();
  CHECK(bus.sent.empty() && IsWindowVisible(bar));
  hide(token);
  std::puts("PASS re-enter with Shell CF_HDROP, single copy, Unicode path, droppedAt, late rejection invalidated");

  for (int i = 0; i < 12; ++i) {
    const auto next = std::to_string(i + 2);
    bar = show(next);
    target = Target(bar);
    if (i % 3 == 0) {
      enter(target.Get(), file.Get(), center(bar), DROPEFFECT_COPY);
      SendMessageW(bar, WM_CANCELMODE, 0, 0);
    } else if (i % 3 == 1) {
      SendMessageW(bar, WM_CLOSE, 0, 0);
    } else {
      enter(target.Get(), file.Get(), center(bar), DROPEFFECT_COPY);
      drop(target.Get(), file.Get(), center(bar), DROPEFFECT_COPY);
      CHECK(bus.sent.size() == 1 && bus.sent.front().name == "drop" && bus.pending);
      bus.sent.clear();
      bus.pending->Success(false);
      bus.pending.reset();
    }
    CHECK(!IsWindowVisible(bar) && bus.sent.size() == 1 && bus.sent.front().name == "cancel");
    CHECK(std::get<std::string>(bus.sent.front().value) == next);
    hide(next);
    bus.sent.clear();
  }
  show("20");
  registrar.plugin.reset();
  CHECK(!Bar() && bus.sent.empty());
  unchanged();
  DestroyWindow(cm);
  std::puts("PASS 12 rebuilds, cancel mode, local close, rejected reply, plugin teardown");
}
}  // namespace

int wmain(int argc, wchar_t** argv) {
  CHECK(argc == 3 && SUCCEEDED(OleInitialize(nullptr)));
  Run(argv[1], argv[2]);
  OleUninitialize();
  std::puts("PASS Windows component only: synthetic IDropTarget calls, no Explorer gesture or peer");
  return 0;
}
