#include "cm_drop_bar.h"

#include <fcntl.h>
#include <io.h>
#include <shlobj.h>
#include <wrl/client.h>

#include <charconv>
#include <cstdio>
#include <filesystem>
#include <string_view>

namespace {
using Microsoft::WRL::ComPtr;
using Value = flutter::EncodableValue;
using Map = flutter::EncodableMap;
using List = flutter::EncodableList;

void Require(bool ok, const char* reason) {
  if (!ok) throw reason;
}

std::wstring Env(const wchar_t* key) {
  std::wstring value(32768, L'\0');
  const DWORD n = GetEnvironmentVariableW(key, value.data(), static_cast<DWORD>(value.size()));
  return n && n < value.size() ? value.substr(0, n) : std::wstring();
}

ULONGLONG Decimal(const std::string& text) {
  ULONGLONG number = 0;
  const auto end = text.data() + text.size();
  const auto parsed = std::from_chars(text.data(), end, number);
  Require(parsed.ec == std::errc{} && parsed.ptr == end && number != 0,
          "invalid unsigned decimal");
  return number;
}

struct LocalFile {
  HANDLE handle = INVALID_HANDLE_VALUE;
  ~LocalFile() { if (handle != INVALID_HANDLE_VALUE) CloseHandle(handle); }

  void Open(const std::wstring& path) {
    const auto host = Env(L"RUNNER_ENVIRONMENT");
    Require(Env(L"GITHUB_ACTIONS") == L"true" && Env(L"RUNNER_OS") == L"Windows" &&
            (host.empty() ? Env(L"ImageOS") == L"win22" : host == L"github-hosted"),
            "hosted Windows runner required");
    auto root = Env(L"RUNNER_TEMP");
    while (!root.empty() && root.back() == L'\\') root.pop_back();
    Require(root.size() > 3 && root[1] == L':' && root[2] == L'\\' &&
            GetDriveTypeW(root.substr(0, 3).c_str()) == DRIVE_FIXED &&
            path.size() > root.size() + 1 && path[root.size()] == L'\\' &&
            _wcsnicmp(path.c_str(), root.c_str(), root.size()) == 0 &&
            path.find_first_of(L"/:\r\n", 2) == std::wstring::npos,
            "expected an absolute local runner-temp path");
    // Reject traversal and reparse points before passing a name to the Shell.
    size_t start = 3;
    for (;;) {
      const auto stop = path.find(L'\\', start);
      const auto component = path.substr(start, stop - start);
      Require(!component.empty() && component.back() != L'.' && component.back() != L' ',
              "invalid path component");
      const DWORD attrs = GetFileAttributesW(path.substr(0, stop).c_str());
      Require(attrs != INVALID_FILE_ATTRIBUTES && !(attrs & FILE_ATTRIBUTE_REPARSE_POINT),
              "missing or redirected fixture");
      if (stop == std::wstring::npos) break;
      start = stop + 1;
    }
    handle = CreateFileW(path.c_str(), FILE_READ_ATTRIBUTES, FILE_SHARE_READ | FILE_SHARE_WRITE,
                         nullptr, OPEN_EXISTING, FILE_FLAG_OPEN_REPARSE_POINT, nullptr);
    BY_HANDLE_FILE_INFORMATION info{};
    Require(handle != INVALID_HANDLE_VALUE && GetFileType(handle) == FILE_TYPE_DISK &&
            GetFileInformationByHandle(handle, &info) && info.nNumberOfLinks == 1 &&
            !(info.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT)),
            "expected a regular test file");
    FILETIME now{};
    GetSystemTimePreciseAsFileTime(&now);
    auto ticks = [](FILETIME value) {
      return (static_cast<ULONGLONG>(value.dwHighDateTime) << 32) | value.dwLowDateTime;
    };
    Require(ticks(now) - ticks(info.ftCreationTime) <= 600ULL * 10000000,
            "fixture must have been created in the last ten minutes");
  }
};

void Call(flutter::Messenger& bus, const char* name, const Value& args) {
  bool ok = false;
  bus.handle({name, args}, std::make_unique<flutter::MethodResultFunctions<Value>>(
      [&](const Value* result) {
        const auto* value = result ? std::get_if<bool>(result) : nullptr;
        ok = value && *value;
      }));
  Require(ok, "CM channel request failed");
}

HWND FindBar() {
  HWND bar = nullptr;
  EnumThreadWindows(GetCurrentThreadId(), [](HWND hwnd, LPARAM output) -> BOOL {
    wchar_t name[128]{};
    if (GetClassNameW(hwnd, name, 128) && !wcscmp(name, L"RustDeskCmDropBar")) {
      *reinterpret_cast<HWND*>(output) = hwnd;
      return FALSE;
    }
    return TRUE;
  }, reinterpret_cast<LPARAM>(&bar));
  Require(bar && IsWindowVisible(bar) && GetWindowThreadProcessId(bar, nullptr) == GetCurrentThreadId(),
          "missing local drop bar");
  UpdateWindow(bar);
  return bar;
}

struct Cursor {
  POINT original{};
  bool moved = false;
  ~Cursor() { Restore(); }
  bool Restore() {
    if (moved && !SetCursorPos(original.x, original.y)) return false;
    moved = false;
    return true;
  }
  void Place(HWND bar) {
    RECT r{};
    Require(GetCursorPos(&original) && GetWindowRect(bar, &r) && !IsRectEmpty(&r),
            "no interactive cursor or drop area");
    const POINT center{(r.left + r.right) / 2, (r.top + r.bottom) / 2};
    Require(WindowFromPoint(center) == bar && SetCursorPos(center.x, center.y),
            "bar not at cursor destination");
    moved = true;
    POINT actual{};
    Require(GetCursorPos(&actual) && WindowFromPoint(actual) == bar, "cursor not over local bar");
    MSG msg{};
    PeekMessageW(&msg, bar, WM_MOUSEMOVE, WM_MOUSEMOVE, PM_REMOVE);
  }
};

// No simulated buttons or direct IDropTarget calls. OLE alone negotiates the
// copy. Only the controller's release authorizes the source to finish it.
class Source final : public IDropSource, public IDropSourceNotify {
 public:
  explicit Source(HWND bar) : bar_(bar) {}
  HRESULT QueryInterface(REFIID iid, void** out) override {
    if (!out) return E_POINTER;
    *out = nullptr;
    if (iid == IID_IUnknown || iid == IID_IDropSource) *out = static_cast<IDropSource*>(this);
    if (iid == __uuidof(IDropSourceNotify)) *out = static_cast<IDropSourceNotify*>(this);
    if (!*out) return E_NOINTERFACE;
    AddRef();
    return S_OK;
  }
  ULONG AddRef() override { return InterlockedIncrement(&refs_); }
  ULONG Release() override {
    const LONG count = InterlockedDecrement(&refs_);
    if (!count) delete this;
    return count;
  }
  HRESULT DragEnterTarget(HWND hwnd) override {
    if (hwnd != bar_) cancel_ = true;
    return S_OK;
  }
  HRESULT DragLeaveTarget() override { return S_OK; }
  HRESULT QueryContinueDrag(BOOL escape, DWORD) override {
    if (escape || !OnBar()) return DRAGDROP_S_CANCEL;
    if (!copy_) return S_OK;
    if (!released_at) {
      if (!ReleaseRequested() || !OnBar()) return DRAGDROP_S_CANCEL;
      released_at = GetTickCount64();
    }
    return DRAGDROP_S_DROP;
  }
  HRESULT GiveFeedback(DWORD effect) override {
    if (OnBar() && effect == DROPEFFECT_COPY && !copy_) {
      copy_ = true;
      if (std::fputs("READY\n", stdout) < 0 || std::fflush(stdout)) cancel_ = true;
      // A stationary cursor may not otherwise wake the drag loop to query us.
      POINT p{};
      if (!GetCursorPos(&p) || WindowFromPoint(POINT{p.x + 1, p.y}) != bar_ ||
          !SetCursorPos(p.x + 1, p.y)) cancel_ = true;
    } else if (copy_ && effect != DROPEFFECT_COPY) {
      cancel_ = true;
    }
    return S_OK;
  }
  ULONGLONG released_at = 0;

 private:
  bool OnBar() const {
    POINT p{};
    return !cancel_ && GetTickCount64() < deadline_ && IsWindowVisible(bar_) &&
           GetCursorPos(&p) && WindowFromPoint(p) == bar_;
  }
  bool ReleaseRequested() const {
    const HANDLE input = GetStdHandle(STD_INPUT_HANDLE);
    char line[10]{};
    size_t n = 0;
    while (n < sizeof(line) && OnBar()) {
      DWORD available = 0;
      if (!PeekNamedPipe(input, nullptr, 0, nullptr, &available, nullptr)) return false;
      if (!available) {
        Sleep(2);
        continue;
      }
      DWORD read = 0;
      if (!ReadFile(input, &line[n], 1, &read, nullptr) || read != 1) return false;
      if (line[n++] == '\n') {
        const std::string_view command(line, n);
        return command == "RELEASE\n" || command == "RELEASE\r\n";
      }
    }
    return false;
  }
  LONG refs_ = 1;
  HWND bar_;
  bool cancel_ = false;
  bool copy_ = false;
  const ULONGLONG deadline_ = GetTickCount64() + 15000;
};

void Run(const std::wstring& path, const std::wstring& argument) {
  LocalFile file;
  file.Open(path);
  Require(!argument.empty() && argument.find_first_not_of(L"0123456789") == std::wstring::npos,
          "expected a decimal token");
  std::string token;
  for (const auto digit : argument) token.push_back(static_cast<char>(digit));
  Decimal(token);
  ComPtr<IShellItem> item;
  ComPtr<IDataObject> data;
  FORMATETC files{CF_HDROP, nullptr, DVASPECT_CONTENT, -1, TYMED_HGLOBAL};
  Require(SUCCEEDED(SHCreateItemFromParsingName(path.c_str(), nullptr, IID_PPV_ARGS(item.GetAddressOf()))) &&
          SUCCEEDED(item->BindToHandler(nullptr, BHID_DataObject, IID_PPV_ARGS(data.GetAddressOf()))) &&
          data->QueryGetData(&files) == S_OK, "Shell CF_HDROP unavailable");

  flutter::PluginRegistrarWindows registrar;
  RegisterCmDropBar(&registrar);
  auto& bus = registrar.bus;
  Require(bus.channel == "rustdesk/cm-drop-bar" && bus.handle, "CM channel missing");
  Call(bus, "show", Map{{"token", token}, {"label", "Drop files here"}, {"cancel", "Cancel"}});
  const HWND bar = FindBar();
  ComPtr<Source> source;
  source.Attach(new Source(bar));
  Cursor cursor;
  cursor.Place(bar);
  DWORD effect = DROPEFFECT_NONE;
  const HRESULT result = DoDragDrop(data.Get(), source.Get(), DROPEFFECT_COPY, &effect);
  const auto finished = GetTickCount64();
  Require(cursor.Restore(), "cursor restore failed");
  if (result != DRAGDROP_S_DROP || effect != DROPEFFECT_COPY || !source.Get()->released_at) {
    std::fprintf(stderr, "OLE result=0x%08lx effect=%lu\n", static_cast<DWORD>(result), effect);
    throw "OLE did not complete a released copy";
  }
  Require(bus.sent.size() == 1 && bus.sent.front().name == "drop" && bus.pending,
          "expected exactly one native drop callback");
  const auto& args = std::get<Map>(bus.sent.front().value);
  const auto& offer = std::get<std::string>(args.at("token"));
  const auto& stamp = std::get<std::string>(args.at("droppedAt"));
  const auto& paths = std::get<List>(args.at("paths"));
  const auto dropped = Decimal(stamp);
  Require(offer == token && dropped >= source.Get()->released_at && dropped <= finished && paths.size() == 1,
          "unexpected native drop metadata");
  const auto& actual = std::get<std::string>(paths.front());
  Require(actual == std::filesystem::path(path).u8string(), "unexpected native file path");
  bus.pending->Success(true);
  Call(bus, "hide", token);
  Require(!IsWindow(bar) && bus.sent.size() == 1, "unexpected bar state after hide");
  Require(std::printf("%s\n%s\n%s\n", offer.c_str(), stamp.c_str(), actual.c_str()) >= 0 &&
          !std::fflush(stdout), "failed writing result");
}
}  // namespace

int wmain(int argc, wchar_t** argv) {
  if (argc != 3 || GetFileType(GetStdHandle(STD_INPUT_HANDLE)) != FILE_TYPE_PIPE ||
      GetFileType(GetStdHandle(STD_OUTPUT_HANDLE)) != FILE_TYPE_PIPE ||
      _setmode(_fileno(stdout), _O_BINARY) == -1 || FAILED(OleInitialize(nullptr))) {
    std::fputs("Expected file, token, piped output and an OLE STA\n", stderr);
    return 1;
  }
  int status = 1;
  try {
    Run(argv[1], argv[2]);
    status = 0;
  } catch (const char* reason) {
    std::fprintf(stderr, "%s\n", reason);
  } catch (...) {
    std::fputs("Unexpected failure in OLE chain\n", stderr);
  }
  OleUninitialize();
  return status;
}
