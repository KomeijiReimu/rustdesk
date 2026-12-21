// Reuse the CI fixture's production header, memory-DC paint handler, JPEG
// encoder and pixel assertions, but not its in-process delivery or entry point.
#pragma warning(push)
// The renamed fixture main no longer gets C++'s implicit return 0.
#pragma warning(disable: 4716)
#define main unused_renderer_unit_test
#include "renderer_test.cpp"
#undef main
#pragma warning(pop)

#include <filesystem>
#include <string>

namespace {
using std::filesystem::path;
constexpr ULONG_PTR local = 0x52535033, remote = 0x52535032;
constexpr COLORREF blue = RGB(0, 0, 255);
constexpr UINT_PTR timeout_timer = 1, finish_timer = 2;

struct Step {
    ULONG_PTR channel;
    DWORD owner;
    std::vector<BYTE> payload;
    LRESULT result;
    COLORREF color;
};
std::vector<Step> steps;
size_t next_step = 0;
bool receiving = false;
ULONGLONG finish_at = 0;

void write_new(const path& file, const void* bytes, DWORD size)
{
    HANDLE out = CreateFileW(file.c_str(), GENERIC_WRITE, 0, nullptr, CREATE_NEW,
        FILE_ATTRIBUTE_NORMAL, nullptr);
    CHECK(out != INVALID_HANDLE_VALUE);
    DWORD written = 0;
    CHECK(WriteFile(out, bytes, size, &written, nullptr) && written == size);
    CHECK(CloseHandle(out));
}

LRESULT __stdcall test_proc(HWND hwnd, UINT msg, WPARAM w, LPARAM l)
{
    if (msg == WM_COPYDATA)
    {
        // The production sender supplies no sender HWND. Only admit the exact
        // synchronous test packets, never arbitrary images from other windows.
        if (steps.empty() || hwnd != g_hwnds.front() || w != 0 || receiving ||
            !(InSendMessageEx(nullptr) & ISMEX_SEND) || next_step >= steps.size())
            return FALSE;
        const auto& step = steps[next_step];
        const auto* data = reinterpret_cast<const COPYDATASTRUCT*>(l);
        CHECK(data && data->lpData && data->dwData == step.channel);
        CHECK(data->cbData == sizeof(DWORD) + step.payload.size());
        const auto* bytes = static_cast<const BYTE*>(data->lpData);
        CHECK(std::memcmp(bytes, &step.owner, sizeof(DWORD)) == 0);
        CHECK(step.payload.empty() || std::memcmp(bytes + sizeof(DWORD),
            step.payload.data(), step.payload.size()) == 0);

        receiving = true;
        const LRESULT result = privacy_screen::receive(hwnd, data);
        CHECK(result == step.result);
        check_pixels(step.color);
        std::printf("Picture step %zu: result %lld, both windows verified\n",
            next_step + 1, static_cast<long long>(result));
        if (++next_step == steps.size())
        {
            // Keep dispatching until SendMessageTimeoutW has its last reply.
            finish_at = GetTickCount64() + 1000;
            CHECK(SetTimer(hwnd, finish_timer, 100, nullptr));
        }
        receiving = false;
        return result;
    }
    return window_proc(hwnd, msg, w, l);
}

void add_window(const WNDCLASSW& wc)
{
    const int left = GetSystemMetrics(SM_XVIRTUALSCREEN);
    HWND hwnd = CreateWindowExW(WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
        wc.lpszClassName, L"", WS_POPUP, left - width - 64, -height - 64,
        width, height, nullptr, nullptr, wc.hInstance, nullptr);
    RECT rect{};
    CHECK(hwnd && GetWindowRect(hwnd, &rect) && rect.right < left);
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
    SetWindowLongPtrW(hwnd, GWLP_USERDATA, reinterpret_cast<LONG_PTR>(dc));
    g_hwnds.push_back(hwnd);
    CHECK(privacy_screen::prepare(hwnd));
    ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    CHECK(IsWindowVisible(hwnd) && GetWindowRect(hwnd, &rect) && rect.right < left);
    privacy_screen::present(hwnd);
}
} // namespace

int wmain(int argc, wchar_t** argv)
{
    CHECK(argc == 2);
    const path dir(argv[1]);
    CHECK(dir.is_absolute() && dir.root_name().native().size() == 2 &&
        dir.root_name().native()[1] == L':' && GetDriveTypeW(dir.root_path().c_str()) == DRIVE_FIXED);
    const DWORD attrs = GetFileAttributesW(dir.c_str());
    CHECK(attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_DIRECTORY) &&
        !(attrs & FILE_ATTRIBUTE_REPARSE_POINT));

    CHECK(SUCCEEDED(CoInitializeEx(nullptr, COINIT_APARTMENTTHREADED)));
    Gdiplus::GdiplusStartupInput input;
    ULONG_PTR token = 0;
    CHECK(Gdiplus::GdiplusStartup(&token, &input, nullptr) == Gdiplus::Ok);
    WNDCLASSW wc{};
    wc.hInstance = GetModuleHandleW(nullptr);
    wc.lpszClassName = L"Qa15513PictureRenderer";
    wc.lpfnWndProc = test_proc;
    CHECK(RegisterClassW(&wc));
    g_bitmapLoader.image = new Gdiplus::Bitmap(32, 32, PixelFormat24bppRGB);
    CHECK(Gdiplus::Graphics(g_bitmapLoader.image).Clear(Gdiplus::Color::Blue) == Gdiplus::Ok);
    privacy_screen::begin_show(42);
    g_privacy_windows_visible = true;
    add_window(wc);
    add_window(wc);
    check_pixels(blue);

    const auto red = jpeg(Gdiplus::Color::Red);
    const auto green = jpeg(Gdiplus::Color::Lime);
    const auto yellow = jpeg(Gdiplus::Color::Yellow);
    write_new(dir / L"red.bin", red.data(), static_cast<DWORD>(red.size()));
    write_new(dir / L"green.bin", green.data(), static_cast<DWORD>(green.size()));
    write_new(dir / L"yellow.bin", yellow.data(), static_cast<DWORD>(yellow.size()));
    steps = {
        { local,  42, red,    1, RGB(255, 0, 0) },
        { remote, 42, green,  1, RGB(0, 255, 0) },
        { local,  42, yellow, 4, RGB(0, 255, 0) },
        { remote, 42, {},     1, RGB(255, 255, 0) },
        { local,  41, red,    0, RGB(255, 255, 0) },
        { local,  42, {},     1, blue },
    };
    HWND first = g_hwnds.front();
    CHECK(SetTimer(first, timeout_timer, 30000, nullptr));
    const auto handle = std::to_string(reinterpret_cast<UINT_PTR>(first));
    const auto pending = dir / L"ready.tmp";
    write_new(pending, handle.data(), static_cast<DWORD>(handle.size()));
    CHECK(MoveFileW(pending.c_str(), (dir / L"ready.txt").c_str()));

    for (;;)
    {
        MSG msg{};
        CHECK(GetMessageW(&msg, nullptr, 0, 0) > 0);
        if (msg.hwnd == first && msg.message == WM_TIMER)
        {
            CHECK(msg.wParam != timeout_timer);
            if (msg.wParam == finish_timer && finish_at && GetTickCount64() >= finish_at)
                break;
        }
        DispatchMessageW(&msg);
    }
    KillTimer(first, timeout_timer);
    KillTimer(first, finish_timer);
    CHECK(next_step == steps.size());
    check_pixels(blue);
    privacy_screen::after_hide();
    for (HWND hwnd : g_hwnds)
    {
        HDC dc = reinterpret_cast<HDC>(SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0));
        HGDIOBJ bitmap = GetCurrentObject(dc, OBJ_BITMAP);
        CHECK(DeleteDC(dc) && DeleteObject(bitmap) && DestroyWindow(hwnd));
    }
    delete g_bitmapLoader.image;
    Gdiplus::GdiplusShutdown(token);
    CoUninitialize();
    return 0;
}
