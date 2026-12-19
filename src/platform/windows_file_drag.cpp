#include "windows_file_drag/session.hpp"
#include <windowsx.h>
#include <wtsapi32.h>
#include <chrono>
#include <cstring>
#include <map>
#include <system_error>
#include <thread>

namespace rd_drag {
using Key = std::pair<int32_t, uint64_t>;
static std::mutex registry_mutex;
static std::map<Key, std::shared_ptr<Session>> sessions;

static bool named(HANDLE object, const wchar_t *expected) {
    wchar_t name[128]; DWORD bytes = 0;
    return GetUserObjectInformationW(object, UOI_NAME, name, sizeof(name), &bytes) && !_wcsicmp(name, expected);
}

static bool interactive() {
    if (!named(GetProcessWindowStation(), L"WinSta0") ||
        !named(GetThreadDesktop(GetCurrentThreadId()), L"Default")) return false;
    HDESK input = OpenInputDesktop(0, FALSE, DESKTOP_READOBJECTS);
    if (!input) return false;
    bool same = named(input, L"Default"); CloseDesktop(input);
    if (!same) return false;
    LPWSTR info = nullptr; DWORD bytes = 0;
    if (!WTSQuerySessionInformationW(WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION,
                                     WTSConnectState, &info, &bytes)) return false;
    bool active = bytes >= sizeof(WTS_CONNECTSTATE_CLASS) && *reinterpret_cast<WTS_CONNECTSTATE_CLASS*>(info) == WTSActive;
    WTSFreeMemory(info); return active;
}

static bool integrity(HANDLE process, DWORD& level) {
    HANDLE token;
    if (!OpenProcessToken(process, TOKEN_QUERY, &token)) return false;
    alignas(TOKEN_MANDATORY_LABEL) BYTE label[sizeof(TOKEN_MANDATORY_LABEL) + SECURITY_MAX_SID_SIZE]; DWORD bytes;
    BOOL ok = GetTokenInformation(token, TokenIntegrityLevel, label, sizeof(label), &bytes); CloseHandle(token);
    if (!ok) return false;
    auto sid = reinterpret_cast<TOKEN_MANDATORY_LABEL*>(label)->Label.Sid;
    if (!IsValidSid(sid) || !*GetSidSubAuthorityCount(sid)) return false;
    level = *GetSidSubAuthority(sid, *GetSidSubAuthorityCount(sid)-1); return true;
}

static bool allowed(POINT point, DWORD own_level) {
    HWND hit = WindowFromPoint(point); DWORD pid = 0, level = 0;
    if (!hit || !GetWindowThreadProcessId(hit, &pid)) return false;
    if (pid == GetCurrentProcessId()) return true;
    HANDLE process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid);
    if (!process) return false;
    bool ok = integrity(process, level) && level <= own_level; CloseHandle(process); return ok;
}

// The privacy guard must recognize the CM's OLE gesture as remote input,
// including the button release on cancellation.
static bool button(const Session& s, DWORD flags) {
    INPUT input{}; input.type = INPUT_MOUSE; input.mi.dwFlags = flags;
    input.mi.dwExtraInfo = s.input_tag;
    return SendInput(1, &input, sizeof(input)) == 1;
}

static bool move_to(const Session& s, POINT p) {
    int x=GetSystemMetrics(SM_XVIRTUALSCREEN), y=GetSystemMetrics(SM_YVIRTUALSCREEN);
    int w=GetSystemMetrics(SM_CXVIRTUALSCREEN), h=GetSystemMetrics(SM_CYVIRTUALSCREEN);
    LONGLONG dx=static_cast<LONGLONG>(p.x)-x, dy=static_cast<LONGLONG>(p.y)-y;
    if (dx<0 || dx>=w || dy<0 || dy>=h) return false;
    INPUT i{}; i.type = INPUT_MOUSE;
    i.mi.dwExtraInfo=s.input_tag;
    i.mi.dwFlags=MOUSEEVENTF_MOVE|MOUSEEVENTF_ABSOLUTE|MOUSEEVENTF_VIRTUALDESK|MOUSEEVENTF_MOVE_NOCOALESCE;
    // Aim at the middle of the desired pixel's normalized bin, not its left edge.
    i.mi.dx=static_cast<LONG>(std::min<LONGLONG>(65535,(dx*65536 + 32768)/w));
    i.mi.dy=static_cast<LONG>(std::min<LONGLONG>(65535,(dy*65536 + 32768)/h));
    return SendInput(1, &i, sizeof(i)) == 1;
}

static bool cursor_at(POINT p) {
    POINT actual; return GetCursorPos(&actual) && actual.x==p.x && actual.y==p.y;
}

class Drop final : public IDropSource {
    LONG refs = 1;
    std::shared_ptr<Session> s;
public:
    explicit Drop(const std::shared_ptr<Session>& session) : s(session) {}
    ULONG STDMETHODCALLTYPE AddRef() override { return InterlockedIncrement(&refs); }
    ULONG STDMETHODCALLTYPE Release() override { ULONG n=InterlockedDecrement(&refs); if (!n) delete this; return n; }
    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID id, void **out) override {
        if (!out) return E_POINTER;
        *out = nullptr;
        if (id != IID_IUnknown && id != IID_IDropSource) return E_NOINTERFACE;
        *out = static_cast<IDropSource*>(this); AddRef(); return S_OK;
    }
    HRESULT STDMETHODCALLTYPE QueryContinueDrag(BOOL escape, DWORD keys) override {
        if (escape || s->stopped) return DRAGDROP_S_CANCEL;
        if (keys & MK_LBUTTON) return S_OK;
        // A local release, disconnect, desktop switch, or stale button-up is
        // never permission to extract even if a target currently offers COPY.
        if (!s->released) return DRAGDROP_S_CANCEL;
        POINT p; { std::lock_guard<std::mutex> lock(s->mutex); p=s->point; }
        if (!interactive() || !cursor_at(p) || !allowed(p,s->integrity) || s->stopped) return DRAGDROP_S_CANCEL;
        s->dropping = true; return DRAGDROP_S_DROP;
    }
    HRESULT STDMETHODCALLTYPE GiveFeedback(DWORD effects) override {
        DWORD pos = GetMessagePos();
        {
            std::lock_guard<std::mutex> lock(s->mutex);
            s->feedback_point = {GET_X_LPARAM(pos), GET_Y_LPARAM(pos)}; s->has_feedback = true;
        }
        s->supplied.notify_all();
        int value = (effects & DROPEFFECT_COPY) ? 1 : 0;
        if (s->feedback != value && !s->stopped) {
            s->feedback=value; s->notify(s->ctx, RD_DRAG_FEEDBACK, value, 0, 0, 0, nullptr);
        }
        return DRAGDROP_S_USEDEFAULTCURSORS;
    }
};

struct Source {
    std::shared_ptr<Session> s;
    HRESULT result = E_PENDING;
    DWORD effect = 0;
};

static LRESULT CALLBACK window_proc(HWND window, UINT msg, WPARAM wp, LPARAM lp) {
    if (msg == WM_NCCREATE) {
        auto cs = reinterpret_cast<CREATESTRUCTW*>(lp);
        SetWindowLongPtrW(window, GWLP_USERDATA, reinterpret_cast<LONG_PTR>(cs->lpCreateParams));
    }
    auto source = reinterpret_cast<Source*>(GetWindowLongPtrW(window, GWLP_USERDATA));
    if (source && msg == WM_LBUTTONDOWN && !source->s->dragging && !source->s->returned) {
        auto& s = source->s;
        // Only our own topmost window takes the initiating press. Remove it
        // before entering OLE so Explorer under the starting point is hittable.
        ReleaseCapture(); ShowWindow(window, SW_HIDE);
        if (!s->stopped) {
            IDataObject *data = make_data(s); Drop *drop = new(std::nothrow) Drop(s);
            s->dragging = true; s->supplied.notify_all();
            source->result = data && drop ? DoDragDrop(data, drop, DROPEFFECT_COPY, &source->effect) : E_OUTOFMEMORY;
            if (drop) drop->Release();
            if (data) data->Release();
        }
        s->returned = true; s->supplied.notify_all(); return 0;
    }
    if (source && msg == WM_CLOSE) { source->s->stopped=true; source->s->supplied.notify_all(); return 0; }
    return DefWindowProcW(window,msg,wp,lp);
}

// OLE owns the STA message loop during hover and target Drop. Keep physical
// input, cancel and the deadline independent of that loop (and of IStream::Read).
static const char *drive(Session& s, DWORD sta) {
    ULONGLONG progress = GetTickCount64(), checked = 0;
    bool down = true, finishing = false;
    const char *failure = nullptr;
    while (!s.returned && !s.stopped && !s.released) {
        auto now = GetTickCount64();
        if (now-checked >= 250) {
            if (!interactive()) { failure="Input desktop changed"; break; }
            checked=now;
        }
        if (now-progress > (finishing || !s.dragging ? 5000u : 120000u)) { failure="File drag timed out"; break; }
        POINT point; bool move, commit, feedback;
        {
            std::unique_lock<std::mutex> lock(s.mutex);
            s.supplied.wait_for(lock, std::chrono::milliseconds(25), [&]{ return s.returned || s.stopped || (s.dragging && s.moved); });
            if (s.returned || s.stopped) break;
            if (!s.dragging) continue;
            point=s.point; move=s.moved; s.moved=false; commit=s.commit;
            feedback=s.has_feedback && s.feedback_point.x==point.x && s.feedback_point.y==point.y;
            if (move && !cursor_at(point)) { s.has_feedback=false; feedback=false; }
        }
        if (move) {
            if (!interactive() || !allowed(point,s.integrity) || !move_to(s,point)) { failure="Cannot move on this input desktop or target"; break; }
            progress=GetTickCount64();
        }
        finishing=commit;
        if (commit && feedback && cursor_at(point)) {
            if (!interactive() || !allowed(point,s.integrity) || s.stopped) { failure="Cannot commit on this input desktop or target"; break; }
            s.released=true;
            if (!button(s,MOUSEEVENTF_LEFTUP)) { s.released=false; failure="Cannot release the virtual mouse button"; break; }
            down=false;
        }
    }
    if (down) {
        s.stopped=true; s.supplied.notify_all();
        // On a switched desktop never inject into the new desktop. Wake the
        // source's private OLE capture loop so it can observe cancellation.
        GUITHREADINFO gui{}; gui.cbSize=sizeof(gui);
        if (GetGUIThreadInfo(sta,&gui) && gui.hwndCapture)
            PostMessageW(gui.hwndCapture, WM_MOUSEMOVE, 0, 0);
        if (interactive() && !button(s,MOUSEEVENTF_LEFTUP) && !failure) failure="Cannot release the virtual mouse button";
    }
    PostThreadMessageW(sta,WM_NULL,0,0);
    return failure;
}

static void pump() {
    MsgWaitForMultipleObjectsEx(0,nullptr,100,QS_ALLINPUT,MWMO_INPUTAVAILABLE);
    MSG msg;
    while (PeekMessageW(&msg,nullptr,0,0,PM_REMOVE)) { TranslateMessage(&msg); DispatchMessageW(&msg); }
}

static const char *gesture(const std::shared_ptr<Session>& s) {
    if (!interactive() || !integrity(GetCurrentProcess(),s->integrity) || !allowed(s->start,s->integrity)) return "Interactive user desktop or target unavailable";
    if (GetAsyncKeyState(VK_LBUTTON)&0x8000) return "Left mouse button already in use";
    s->descriptor=static_cast<CLIPFORMAT>(RegisterClipboardFormatW(L"FileGroupDescriptorW"));
    s->contents=static_cast<CLIPFORMAT>(RegisterClipboardFormatW(L"FileContents"));
    s->performed=static_cast<CLIPFORMAT>(RegisterClipboardFormatW(L"Performed DropEffect"));
    s->logical=static_cast<CLIPFORMAT>(RegisterClipboardFormatW(L"Logical Performed DropEffect"));
    s->pasted=static_cast<CLIPFORMAT>(RegisterClipboardFormatW(L"Paste Succeeded"));
    if (!s->descriptor || !s->contents || !s->performed || !s->logical || !s->pasted) return "Cannot register virtual file formats";
    WNDCLASSW wc{}; wc.hInstance=GetModuleHandleW(nullptr); wc.lpfnWndProc=window_proc; wc.lpszClassName=L"RustDeskVirtualFileDragSource";
    if (!RegisterClassW(&wc) && GetLastError()!=ERROR_CLASS_ALREADY_EXISTS) return "Cannot register source window";
    Source source{s};
    HWND window=CreateWindowExW(WS_EX_TOOLWINDOW|WS_EX_TOPMOST,wc.lpszClassName,L"",WS_POPUP,
                                s->start.x,s->start.y,2,2,nullptr,nullptr,wc.hInstance,&source);
    if (!window) return "Cannot create source window";
    s->window=window;
    ShowWindow(window,SW_SHOWNOACTIVATE);
    SetCapture(window);
    const char *error=nullptr;
    if (s->stopped || !interactive() || WindowFromPoint(s->start)!=window || GetCapture()!=window || !move_to(*s,s->start))
        error="Cannot position initial source window";
    if (!error) {
        ULONGLONG before=GetTickCount64();
        while (!cursor_at(s->start) && !s->stopped && GetTickCount64()-before<500) Sleep(1);
        if (s->stopped || !cursor_at(s->start) || WindowFromPoint(s->start)!=window || GetCapture()!=window ||
            !interactive() || (GetAsyncKeyState(VK_LBUTTON)&0x8000) || !button(*s,MOUSEEVENTF_LEFTDOWN))
            error="Cannot start drag at the source window";
    }
    if (!error) {
        DWORD sta=GetCurrentThreadId(); const char *driver_error=nullptr;
        try {
            std::thread driver([&]{ driver_error=drive(*s,sta); });
            while (!s->returned && !s->stopped) pump();
            s->returned=true; s->supplied.notify_all(); driver.join();
        } catch (const std::system_error&) {
            s->stopped=true; if (interactive()) button(*s,MOUSEEVENTF_LEFTUP);
            driver_error="Cannot start drag input worker";
        }
        if (driver_error) error=driver_error;
        if (!error && (source.result!=DRAGDROP_S_DROP || !(source.effect&DROPEFFECT_COPY))) error="File drop cancelled or rejected";
    }
    if (GetCapture()==window) ReleaseCapture();
    DestroyWindow(window); s->window=nullptr;
    CloseHandle(s->reservation); s->reservation=nullptr;
    if (error) return error;
    s->activity=GetTickCount64();
    // The drag gesture is over, but another process can still own marshaled
    // streams/the data object. Keep servicing their STA until target completion.
    while (!s->stopped && (s->in_operation || s->streams ||
           (s->data_alive && !s->ended_operation && !s->success_report))) {
        if (GetTickCount64()-s->activity>120000) return "Drop target did not finish extraction";
        pump();
    }
    if (s->failure) return s->failure;
    if (s->stopped) return "File drag cancelled";
    return s->extracted ? nullptr : "Drop target did not extract the files";
}

static void run(Key key, const std::shared_ptr<Session>& s) {
    const char *error="Cannot initialize OLE source apartment";
    if (SUCCEEDED(OleInitialize(nullptr))) {
        error=gesture(s); s->stopped=true; OleUninitialize();
    }
    {
        std::lock_guard<std::mutex> lock(registry_mutex); sessions.erase(key);
    }
    s->notify(s->ctx,RD_DRAG_END,0,0,0,0,error); s->release(s->ctx);
}

static std::shared_ptr<Session> lookup(int32_t conn,uint64_t offer) {
    std::lock_guard<std::mutex> lock(registry_mutex);
    auto it=sessions.find({conn,offer}); return it==sessions.end()?nullptr:it->second;
}

static void update(int32_t conn,uint64_t offer,POINT p,bool commit) {
    auto s=lookup(conn,offer); if (!s) return;
    std::lock_guard<std::mutex> lock(s->mutex);
    if (s->stopped || s->commit) return;
    s->point=p; s->moved=true; s->commit=commit; s->supplied.notify_all();
}
} // namespace rd_drag

extern "C" uint8_t rd_file_drag_begin(int32_t conn, uint64_t offer, const RdDragEntry *entries, uint32_t count,
    int32_t x, int32_t y, uintptr_t input_tag, void *ctx, RdDragNotify notify, RdDragFree release) {
    using namespace rd_drag;
    if (!entries || !count || count>4096 || !notify || !release) return 0;
    try {
        auto s=std::make_shared<Session>(); s->ctx=ctx; s->notify=notify; s->release=release; s->start=s->point={x,y};
        s->input_tag=input_tag;
        // CM processes in the same interactive session share one physical pointer.
        s->reservation=CreateMutexW(nullptr,FALSE,L"Local\\RustDesk.VirtualFileDrag.Default");
        if (!s->reservation || GetLastError()==ERROR_ALREADY_EXISTS) return 0;
        s->entries.reserve(count);
        for (uint32_t i=0; i<count; ++i) {
            auto p=reinterpret_cast<const wchar_t*>(entries[i].name);
            if (!p) return 0;
            size_t n=wcsnlen(p,MAX_PATH); if (!n || n==MAX_PATH) return 0;
            s->entries.push_back({std::wstring(p,n),entries[i].size,entries[i].directory!=0});
        }
        Key key{conn,offer}; std::lock_guard<std::mutex> lock(registry_mutex);
        if (!sessions.emplace(key,s).second) return 0;
        try { std::thread(run,key,s).detach(); }
        catch (...) { sessions.erase(key); throw; }
        return 1;
    } catch (const std::exception&) { return 0; }
}

extern "C" void rd_file_drag_over(int32_t c,uint64_t o,int32_t x,int32_t y) { rd_drag::update(c,o,{x,y},false); }
extern "C" void rd_file_drag_commit(int32_t c,uint64_t o,int32_t x,int32_t y) { rd_drag::update(c,o,{x,y},true); }
extern "C" void rd_file_drag_cancel(int32_t c,uint64_t o) {
    auto s=rd_drag::lookup(c,o); if (!s) return;
    std::lock_guard<std::mutex> lock(s->mutex); s->stopped=true; s->supplied.notify_all();
}
extern "C" void rd_file_drag_close(int32_t conn) {
    std::lock_guard<std::mutex> all(rd_drag::registry_mutex);
    for (auto& entry:rd_drag::sessions) if (entry.first.first==conn) {
        auto& s=entry.second; std::lock_guard<std::mutex> lock(s->mutex); s->stopped=true; s->supplied.notify_all();
    }
}
extern "C" void rd_file_drag_supply(int32_t c,uint64_t o,uint32_t id,const uint8_t *data,uint32_t n,const char *error) {
    auto s=rd_drag::lookup(c,o); if (!s) return;
    std::lock_guard<std::mutex> lock(s->mutex);
    if (!id || s->waiting!=id || s->stopped) return;
    s->reply_ok=(!error || !*error) && n==s->wanted && data;
    if (s->reply_ok) memcpy(s->destination,data,n);
    s->waiting=0; s->supplied.notify_all();
}
