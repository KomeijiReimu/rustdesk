// CI only: ordinary, off-screen windows with memory DCs. No desktop capture,
// real user files, input hooks or broker process are required.
#include <windows.h>
#include <wincodec.h>
#include <gdiplus.h>
#include <tchar.h>
#include <algorithm>
#include <cstdio>
#include <cstdlib>
#include <memory>
#include <vector>

#define CHECK(expr) do { if (!(expr)) { std::fprintf(stderr, "Line %d: %s\n", __LINE__, #expr); std::exit(1); } } while (0)

std::vector<HWND> g_hwnds;
bool g_privacy_windows_visible = false;
void DebugLogLastError(const TCHAR*) { CHECK(false); }
struct Stock {
    Gdiplus::Bitmap* image;
    Gdiplus::Bitmap* GetBitmap() { return image; }
} g_bitmapLoader{};

#include "privacy_screen.h"

constexpr int width = 480, height = 300;
LRESULT __stdcall window_proc(HWND hwnd, UINT msg, WPARAM w, LPARAM l)
{
    if (msg == WM_PAINT)
    {
        PAINTSTRUCT ps{};
        BeginPaint(hwnd, &ps);
        HDC dc = reinterpret_cast<HDC>(GetWindowLongPtr(hwnd, GWLP_USERDATA));
        if (dc)
            privacy_screen::paint(hwnd, dc);
        EndPaint(hwnd, &ps);
        return 0;
    }
    return DefWindowProc(hwnd, msg, w, l);
}

std::vector<BYTE> jpeg(const Gdiplus::Color& color)
{
    Gdiplus::Bitmap bitmap(32, 32, PixelFormat24bppRGB);
    CHECK(Gdiplus::Graphics(&bitmap).Clear(color) == Gdiplus::Ok);
    Microsoft::WRL::ComPtr<IStream> stream;
    CHECK(SUCCEEDED(CreateStreamOnHGlobal(nullptr, TRUE, stream.GetAddressOf())));
    const CLSID encoder = { 0x557cf401, 0x1a04, 0x11d3, { 0x9a, 0x73, 0, 0, 0xf8, 0x1e, 0xf3, 0x2e } };
    CHECK(bitmap.Save(stream.Get(), &encoder) == Gdiplus::Ok);
    STATSTG stat{};
    CHECK(SUCCEEDED(stream->Stat(&stat, STATFLAG_NONAME)));
    CHECK(SUCCEEDED(stream->Seek({}, STREAM_SEEK_SET, nullptr)));
    std::vector<BYTE> bytes(1 + stat.cbSize.LowPart);
    ULONG read = 0;
    CHECK(stream->Read(bytes.data() + 1, stat.cbSize.LowPart, &read) == S_OK && read == stat.cbSize.LowPart);
    return bytes;
}

LRESULT deliver(bool local, const std::vector<BYTE>& image, DWORD owner = 42)
{
    std::vector<BYTE> bytes(sizeof(owner));
    std::memcpy(bytes.data(), &owner, sizeof(owner));
    bytes.insert(bytes.end(), image.begin(), image.end());
    COPYDATASTRUCT data{};
    data.dwData = local ? 0x52535033 : 0x52535032;
    data.cbData = static_cast<DWORD>(bytes.size());
    data.lpData = bytes.data();
    return privacy_screen::receive(g_hwnds.front(), &data);
}

void check_pixels(COLORREF expected, DWORD owner = 42)
{
    for (HWND hwnd : g_hwnds)
    {
        CHECK(reinterpret_cast<UINT_PTR>(GetPropA(hwnd, privacy_screen::painted_owner)) == owner);
        BYTE alpha = 0;
        DWORD flags = 0;
        CHECK(GetLayeredWindowAttributes(hwnd, nullptr, &alpha, &flags) && alpha == 255 && (flags & LWA_ALPHA));
        HDC dc = reinterpret_cast<HDC>(GetWindowLongPtr(hwnd, GWLP_USERDATA));
        const COLORREF pixel = GetPixel(dc, width / 2, height / 2);
        CHECK(pixel != CLR_INVALID);
        CHECK(abs(GetRValue(pixel) - GetRValue(expected)) < 8);
        CHECK(abs(GetGValue(pixel) - GetGValue(expected)) < 8);
        CHECK(abs(GetBValue(pixel) - GetBValue(expected)) < 8);
    }
}

int main()
{
    CHECK(SUCCEEDED(CoInitializeEx(nullptr, COINIT_APARTMENTTHREADED)));
    Gdiplus::GdiplusStartupInput input;
    ULONG_PTR token = 0;
    CHECK(Gdiplus::GdiplusStartup(&token, &input, nullptr) == Gdiplus::Ok);
    WNDCLASS wc{};
    wc.hInstance = GetModuleHandle(nullptr);
    wc.lpszClassName = L"RustDeskPrivacyPaintTest";
    wc.lpfnWndProc = window_proc;
    CHECK(RegisterClass(&wc));
    g_bitmapLoader.image = new Gdiplus::Bitmap(32, 32, PixelFormat24bppRGB);
    CHECK(Gdiplus::Graphics(g_bitmapLoader.image).Clear(Gdiplus::Color::Blue) == Gdiplus::Ok);
    privacy_screen::begin_show(42);
    g_privacy_windows_visible = true;
    for (int i = 0; i < 2; ++i)
    {
        HWND hwnd = CreateWindowEx(WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            wc.lpszClassName, L"", WS_POPUP, -9000, -9000, width, height, nullptr, nullptr, wc.hInstance, nullptr);
        CHECK(hwnd);
        HDC dc = CreateCompatibleDC(nullptr);
        BITMAPINFO info{};
        info.bmiHeader.biSize = sizeof(BITMAPINFOHEADER);
        info.bmiHeader.biWidth = width;
        info.bmiHeader.biHeight = -height;
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        void* pixels = nullptr;
        HBITMAP bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &pixels, nullptr, 0);
        CHECK(dc && bitmap && SelectObject(dc, bitmap));
        SetWindowLongPtr(hwnd, GWLP_USERDATA, reinterpret_cast<LONG_PTR>(dc));
        g_hwnds.push_back(hwnd);
        CHECK(privacy_screen::prepare(hwnd));
        ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        privacy_screen::present(hwnd);
    }
    check_pixels(RGB(0, 0, 255));
    const auto red = jpeg(Gdiplus::Color::Red);
    const auto green = jpeg(Gdiplus::Color::Lime);
    const auto yellow = jpeg(Gdiplus::Color::Yellow);
    CHECK(deliver(true, red) == 1);
    check_pixels(RGB(255, 0, 0));
    CHECK(deliver(false, green) == 1);
    CHECK(deliver(true, yellow) == 4);
    check_pixels(RGB(0, 255, 0));
    CHECK(deliver(false, {}) == 1);
    check_pixels(RGB(255, 255, 0));
    CHECK(deliver(true, { 0, 0xff, 0xd8, 0xff, 0xd9 }) == 2);
    check_pixels(RGB(0, 0, 255));
    CHECK(deliver(false, green) == 1);
    privacy_screen::begin_show(43);
    CHECK(deliver(true, red) == 0);
    check_pixels(RGB(0, 0, 255), 43);
    ShowWindow(g_hwnds.back(), SW_HIDE);
    CHECK(deliver(true, red, 43) == 3);
    privacy_screen::after_hide();
    for (HWND hwnd : g_hwnds)
    {
        HDC dc = reinterpret_cast<HDC>(SetWindowLongPtr(hwnd, GWLP_USERDATA, 0));
        HGDIOBJ bitmap = GetCurrentObject(dc, OBJ_BITMAP);
        DeleteDC(dc);
        DeleteObject(bitmap);
        DestroyWindow(hwnd);
    }
    delete g_bitmapLoader.image;
    Gdiplus::GdiplusShutdown(token);
    CoUninitialize();
    std::puts("Privacy renderer: first frame, local, override, reset, corrupt, handoff and incomplete coverage passed");
}
