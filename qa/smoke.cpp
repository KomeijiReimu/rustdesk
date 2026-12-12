// Run pinned TestAppDebug window code without the DLL entry point or any other process.
#include "pch.h"
#include <map>
BOOL observe_alpha(HWND, COLORREF, BYTE, DWORD);
BOOL observe_paint(HWND, const PAINTSTRUCT*);
#define SetLayeredWindowAttributes observe_alpha
#define EndPaint observe_paint
#define main upstream_debug_main
#include "dllmain.cpp"
#undef main
#undef EndPaint
#undef SetLayeredWindowAttributes

#define CHECK(x) do { if (!(x)) { fprintf(stderr, "FAIL line %d: %s (last error %lu)\n", __LINE__, #x, GetLastError()); exit(1); } } while (false)
using Bytes = std::vector<BYTE>;
using Frame = std::vector<DWORD>;
constexpr int pending = -2, stock_mode = -1, any_mode = -3;
std::map<HWND, bool> staged;
HWND first;
Frame stock, last_frame;
int expected = any_mode;
int presentations = 0;
bool hiding = false, fail_present = false, completed = false;
const wchar_t* local_path;
const RECT square = {0, 0, 640, 640};

Bytes stripes()
{
    using namespace Gdiplus;
    Bitmap bmp(320, 80, PixelFormat24bppRGB);
    const Color colors[] = { Color::Red, Color::Lime, Color::Blue, Color::Yellow };
    for (int y = 0; y < 80; ++y)
        for (int x = 0; x < 320; ++x)
            CHECK(bmp.SetPixel(x, y, colors[x / 80]) == Ok);
    Microsoft::WRL::ComPtr<IStream> stream;
    CHECK(SUCCEEDED(CreateStreamOnHGlobal(nullptr, TRUE, stream.GetAddressOf())));
    const CLSID jpeg = {0x557cf401, 0x1a04, 0x11d3, {0x9a, 0x73, 0, 0, 0xf8, 0x1e, 0xf3, 0x2e}};
    CHECK(bmp.Save(stream.Get(), &jpeg, nullptr) == Ok);
    STATSTG info = {};
    CHECK(SUCCEEDED(stream->Stat(&info, STATFLAG_NONAME)) && info.cbSize.QuadPart < 1024 * 1024);
    Bytes result(1 + info.cbSize.LowPart);
    LARGE_INTEGER start = {};
    CHECK(SUCCEEDED(stream->Seek(start, STREAM_SEEK_SET, nullptr)));
    CHECK(stream->Read(result.data() + 1, info.cbSize.LowPart, nullptr) == S_OK);
    return result;
}

void write_file(const wchar_t* path, const Bytes& data)
{
    HANDLE file = CreateFileW(path, GENERIC_WRITE, 0, nullptr, CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL, nullptr);
    CHECK(file != INVALID_HANDLE_VALUE);
    DWORD written = 0;
    CHECK(WriteFile(file, data.data(), static_cast<DWORD>(data.size()), &written, nullptr) && written == data.size());
    CHECK(CloseHandle(file));
}

LRESULT send_picture(HWND hwnd, Bytes image, ULONG_PTR tag = 0x52535031)
{
    COPYDATASTRUCT data = { tag, static_cast<DWORD>(image.size()), image.data() };
    return SendMessageW(hwnd, WM_COPYDATA, 0, reinterpret_cast<LPARAM>(&data));
}

void check_cover(HWND hwnd)
{
    CHECK(IsWindowVisible(hwnd));
    DWORD affinity = 0, flags = 0;
    BYTE opacity = 0;
    CHECK(GetWindowDisplayAffinity(hwnd, &affinity) && affinity == WDA_EXCLUDEFROMCAPTURE);
    CHECK(GetLayeredWindowAttributes(hwnd, nullptr, &opacity, &flags) && flags == LWA_ALPHA && opacity == 255);
}

// No capture exception: sample the production paint routine in a private memory DC.
Frame render(HWND hwnd, int mode, bool visible = true)
{
    if (visible) check_cover(hwnd);
    RECT rc;
    CHECK(GetClientRect(hwnd, &rc) && rc.right >= 480 && rc.bottom >= 480);
    BITMAPINFO bi = {};
    bi.bmiHeader.biSize = sizeof(BITMAPINFOHEADER);
    bi.bmiHeader.biWidth = rc.right;
    bi.bmiHeader.biHeight = -rc.bottom;
    bi.bmiHeader.biPlanes = 1;
    bi.bmiHeader.biBitCount = 32;
    DWORD* pixels = nullptr;
    HDC dc = CreateCompatibleDC(nullptr);
    CHECK(dc);
    HBITMAP dib = CreateDIBSection(dc, &bi, DIB_RGB_COLORS, reinterpret_cast<void**>(&pixels), nullptr, 0);
    CHECK(dib && pixels);
    auto previous = SelectObject(dc, dib);
    CHECK(previous);
    OnPaintGdiPlus(hwnd, dc);
    GdiFlush();
    std::vector<DWORD> frame(pixels, pixels + rc.right * rc.bottom);
    for (auto& c : frame) c &= 0x00ffffff;
    CHECK(SelectObject(dc, previous));
    CHECK(DeleteObject(dib));
    CHECK(DeleteDC(dc));
    if (mode == stock_mode || mode == any_mode) return frame;
    auto pixel = [&](int x, int y) { return frame[(rc.bottom * y / 100) * rc.right + rc.right * x / 100]; };
    auto left = pixel(10, 50), right = pixel(90, 50), top = pixel(10, 10);
    printf("picture mode=%d %ldx%ld left=%06lx right=%06lx top=%06lx\n", mode, rc.right, rc.bottom, left, right, top);
    if (mode == pending) {
        CHECK(std::all_of(frame.begin(), frame.end() - 80 * rc.right, [](DWORD c) { return !c; }));
    } else if (mode == 0) {
        CHECK((left & 0x00f000) == 0x00f000 && (left & 0xf000f0) == 0);
        CHECK((right & 0x0000f0) == 0x0000f0 && (right & 0xf0f000) == 0);
        CHECK(top == left);
    } else {
        CHECK((left & 0xf00000) == 0xf00000 && (left & 0x00f0f0) == 0);
        CHECK((right & 0xf0f000) == 0xf0f000 && (right & 0x0000f0) == 0);
        CHECK(top == (mode == 1 ? 0 : left));
    }
    int white = 0, black = 0;
    for (int y = rc.bottom - 80; y < rc.bottom; ++y)
        for (int x = 0; x < rc.right; ++x) {
            const auto c = frame[y * rc.right + x];
            if ((c & 0xc0c0c0) == 0xc0c0c0) ++white;
            if (!c) ++black;
        }
    CHECK(white > 50 && black > 500);
    return frame;
}

// Observe real WM_PAINT completions, not just the final result after SHOW.
// Mirror each monitored paint to a private DC without capturing the desktop.
BOOL observe_paint(HWND hwnd, const PAINTSTRUCT* ps)
{
    const BOOL ok = EndPaint(hwnd, ps);
    if (staged.count(hwnd)) staged[hwnd] = true;
    if (hwnd == first && IsWindowVisible(hwnd)) {
        CHECK(!hiding);
        last_frame = render(hwnd, expected, false);
        if (expected == stock_mode) CHECK(last_frame == stock);
    }
    return ok;
}

BOOL observe_alpha(HWND hwnd, COLORREF color, BYTE alpha, DWORD flags)
{
    CHECK(flags == LWA_ALPHA);
    if (!alpha) {
        CHECK(!IsWindowVisible(hwnd));
        staged[hwnd] = false;
    } else if (IsWindowVisible(hwnd)) {
        CHECK(alpha == 255 && staged.count(hwnd) && staged[hwnd]);
        staged.erase(hwnd);
        if (hwnd == first) {
            if (fail_present) return FALSE;
            ++presentations;
        }
    }
    return SetLayeredWindowAttributes(hwnd, color, alpha, flags);
}

void hide()
{
    hiding = true;
    SendMessageW(first, WM_RUSTDESK_HIDE_WINDOWS, 0, 0);
    for (auto hwnd : g_hwnds) CHECK(!IsWindowVisible(hwnd));
    hiding = false;
    expected = any_mode;
}

void show(int mode)
{
    expected = mode;
    const int before = presentations;
    SendMessageW(first, WM_RUSTDESK_SHOW_WINDOWS, mode == pending, 0);
    CHECK(presentations == before + 1);
    for (auto hwnd : g_hwnds) check_cover(hwnd);
    CHECK(last_frame == render(first, mode));
    expected = any_mode;
}

void __stdcall run(HWND, UINT, UINT_PTR id, DWORD)
{
    CHECK(KillTimer(nullptr, id));
    first = g_hwnds.at(0);
    hide(); // Upstream debug build shows all windows on startup.
    auto payload = stripes();
    CHECK(ResizePrivacyWindow(first, square));
    CHECK(!send_picture(first, payload));
    stock = render(first, stock_mode, false);
    show(stock_mode);
    CHECK(std::any_of(stock.begin(), stock.end(), [](DWORD c) { return c != 0; }));
    printf("PASS stock fallback; %zu real monitors, WDA_EXCLUDEFROMCAPTURE and opaque layered window\n", g_hwnds.size());
    hide();
    write_file(local_path, payload);
    show(0);
    payload[0] = 1;
    CHECK(send_picture(first, payload) == 1);
    SendMessageW(first, WM_RUSTDESK_SHOW_WINDOWS, 0, 0);
    render(first, 1);
    // Add another live upstream window with a different aspect even on a one-monitor runner.
    HWND second = CreateWin(g_module, g_zbid, WindowTitle, ClassName, RECT{0, 0, 480, 640});
    CHECK(second);
    g_hwnds.push_back(second);
    ShowWindow(second, SW_SHOW);
    render(second, 1);
    payload[0] = 2;
    CHECK(send_picture(second, payload) == 1);
    auto stretched = render(first, 2);
    render(second, 2);
    CHECK(!send_picture(first, payload, 77));
    CHECK(!send_picture(first, {255, 0}));
    CHECK(!send_picture(first, Bytes(4 * 1024 * 1024 + 2)));
    Bytes bad = payload;
    bad.pop_back();
    CHECK(!send_picture(first, bad));
    bad = payload;
    bad[0] = 3;
    CHECK(!send_picture(first, bad));
    bad = payload;
    size_t i = 1;
    while (i + 8 < bad.size() && (bad[i] != 0xff || bad[i + 1] != 0xc0)) ++i;
    CHECK(i + 8 < bad.size());
    bad[i + 7] = 0x10; bad[i + 8] = 1; // 4097 wide
    CHECK(!send_picture(first, bad));
    bad = payload;
    bad[i + 1] = 0xc2;
    CHECK(!send_picture(first, bad));
    CHECK(render(first, 2) == stretched);
    puts("PASS local default, live swap from one window, second cover, indicator, malformed input retained previous picture");
    SendMessageW(first, WM_RUSTDESK_REFRESH_WINDOWS, 0, 0);
    CHECK(!IsWindow(second));
    for (auto hwnd : g_hwnds) check_cover(hwnd);
    CHECK(ResizePrivacyWindow(first, square));
    CHECK(render(first, 2) == stretched);
    CHECK(send_picture(first, {255}) == 1);
    render(first, 0);
    CHECK(send_picture(first, payload) == 1);
    hide();
    CHECK(!IsWindowVisible(first) && !send_picture(first, payload));
    show(0);
    write_file(local_path, bad);
    CHECK(send_picture(first, {255}) == 1);
    CHECK(render(first, -1) == stock);
    CHECK(send_picture(first, payload) == 1);
    hide();
    show(stock_mode);
    hide();
    puts("PASS monitor refresh, reset, hide/reopen, corrupt default restored original stock pixels");

    show(pending);
    CHECK(send_picture(first, {255}) && last_frame == stock);
    hide();
    show(pending); // Retained stock after reset must never be presented.
    CHECK(send_picture(first, payload) && last_frame == stretched);
    SendMessageW(first, WM_RUSTDESK_SHOW_WINDOWS, 1, 0);
    CHECK(render(first, 2) == stretched);
    CHECK(!send_picture(first, bad) && render(first, 2) == stretched);
    hide();
    hide();
    payload[0] = 0;
    write_file(local_path, payload);
    show(pending);
    CHECK(!send_picture(first, bad) && last_frame == render(first, 0));
    hide();
    show(pending);
    CHECK(send_picture(first, {255}) && last_frame == render(first, 0));
    hide();
    puts("STEP refresh while pending");
    show(pending);
    SendMessageW(first, WM_RUSTDESK_REFRESH_WINDOWS, 0, 0);
    CHECK(ResizePrivacyWindow(first, square));
    render(first, pending);
    puts("STEP enqueue prior upload timer, hide and reopen");
    // Don't block inside this timer callback waiting for another generated timer.
    const auto old_id = privacy_screen::upload_timer;
    CHECK(old_id);
    CHECK(PostThreadMessageW(GetCurrentThreadId(), WM_TIMER, old_id,
        reinterpret_cast<LPARAM>(&privacy_screen::check_upload)));
    MSG stale = {};
    CHECK(PeekMessageW(&stale, nullptr, WM_TIMER, WM_TIMER, PM_REMOVE));
    CHECK(!stale.hwnd && stale.message == WM_TIMER && stale.wParam == old_id &&
        stale.lParam == reinterpret_cast<LPARAM>(&privacy_screen::check_upload));
    hide();
    show(pending);
    puts("STEP deliver stale callback to fresh session");
    reinterpret_cast<TIMERPROC>(stale.lParam)(nullptr, stale.message, stale.wParam, stale.time);
    render(first, pending);
    hide();
    puts("STEP simulate failed presentation (pinned DebugLogLastError only writes OutputDebugString)");
    fail_present = true;
    SendMessageW(first, WM_RUSTDESK_SHOW_WINDOWS, 1, 0);
    CHECK(!IsWindowVisible(first));
    fail_present = false;
    hide();
    puts("PASS synchronous pending, footer, successful/corrupt deliveries, repeated SHOW/HIDE, reset, stale timer, presentation failure");

    // Rust posts SHOW. Exercise the real pre-DispatchMessage path in UwU.
    puts("STEP post SHOW(wParam=1) through native message loop");
    expected = pending;
    const int before = presentations;
    static int previous;
    previous = before;
    CHECK(PostMessageW(first, WM_RUSTDESK_SHOW_WINDOWS, 1, 0));
    CHECK(SetTimer(nullptr, 0, 250, [](HWND, UINT, UINT_PTR timer, DWORD) {
        puts("STEP verify posted SHOW");
        CHECK(KillTimer(nullptr, timer));
        CHECK(presentations == previous + 1 && last_frame == render(first, pending));
        expected = any_mode;
        puts("STEP wait 38s for real upload timer fallback");
        CHECK(SetTimer(nullptr, 0, 38000, [](HWND, UINT, UINT_PTR done, DWORD) {
            puts("STEP verify fallback, hide and post shutdown");
            CHECK(KillTimer(nullptr, done));
            CHECK(last_frame == render(first, 0));
            hide();
            puts("PASS posted SHOW(wParam=1) and real upload timeout to local default");
            completed = true;
            CHECK(PostThreadMessageW(GetCurrentThreadId(), WM_RUSTDESK_SHUTDOWN_WINDOWS, 0, 0));
        }));
    }));
}

int wmain(int argc, wchar_t** argv)
{
    setvbuf(stdout, nullptr, _IONBF, 0);
    puts("STEP initialize native renderer");
    CHECK(argc == 2);
    local_path = argv[1];
    CHECK(SetTimer(nullptr, 0, 100, run));
    CHECK(UwU(GetModuleHandleW(nullptr)) == 0 && completed);
    puts("PASS clean native shutdown");
    return 0;
}
