#pragma once

#include <shlobj.h>
#include <shlwapi.h>
#include <wrl/client.h>

#pragma comment(lib, "shlwapi.lib")

namespace privacy_screen
{
    constexpr DWORD max_payload = 1 + 4 * 1024 * 1024;

    // Owned by the same window thread as g_hwnds. Keep no stream or sender memory.
    struct Picture
    {
        std::unique_ptr<BYTE[]> pixels;
        UINT width = 0, height = 0;
        BYTE mode = 0;
    } current;

    UINT_PTR upload_timer = 0;
    ULONGLONG upload_deadline = 0;

    // Only the normalized, single-scan baseline JPEG format is expected. Bound
    // the frame before handing even the header to the Windows JPEG decoder.
    bool baseline(const BYTE* jpeg, UINT size, UINT& width, UINT& height)
    {
        if (size < 4 || jpeg[0] != 0xff || jpeg[1] != 0xd8 ||
            jpeg[size - 2] != 0xff || jpeg[size - 1] != 0xd9)
            return false;

        UINT channels = 0;
        for (UINT i = 2; i + 4 <= size; )
        {
            if (jpeg[i++] != 0xff)
                return false;
            const BYTE marker = jpeg[i++];
            const UINT length = jpeg[i] * 256 + jpeg[i + 1];
            if (length < 2 || length > size - i)
                return false;
            if (marker == 0xc0)
            {
                if (channels || length < 8 || jpeg[i + 2] != 8)
                    return false;
                height = jpeg[i + 3] * 256 + jpeg[i + 4];
                width = jpeg[i + 5] * 256 + jpeg[i + 6];
                channels = jpeg[i + 7];
                if (!width || !height || width > 4096 || height > 4096 ||
                    (channels != 1 && channels != 3) || length != 8 + 3 * channels)
                    return false;
            }
            else if (marker == 0xda)
            {
                if (!channels || length != 6 + 2 * channels || jpeg[i + 2] != channels ||
                    i + length >= size - 2)
                    return false;
                // Inside the scan only stuffed FF bytes and restart markers are valid.
                for (i += length; i < size - 2; ++i)
                {
                    if (jpeg[i] != 0xff)
                        continue;
                    if (++i >= size - 2 || (jpeg[i] != 0 && (jpeg[i] < 0xd0 || jpeg[i] > 0xd7)))
                        return false;
                }
                return true;
            }
            else if (marker != 0xe0 && marker != 0xdb && marker != 0xc4 && marker != 0xdd)
                return false;
            i += length;
        }
        return false;
    }

    bool update(const BYTE* data, DWORD size)
    {
        Picture next;
        if (size <= 1 || size > max_payload || data[0] > 2 ||
            !baseline(data + 1, size - 1, next.width, next.height))
            return false;

        using Microsoft::WRL::ComPtr;
        ComPtr<IStream> stream;
        stream.Attach(SHCreateMemStream(data + 1, size - 1));
        ComPtr<IWICBitmapDecoder> decoder;
        ComPtr<IWICBitmapFrameDecode> frame;
        ComPtr<IWICBitmapSource> source;
        UINT w = 0, h = 0;
        if (!stream || FAILED(CoCreateInstance(CLSID_WICJpegDecoder, nullptr, CLSCTX_INPROC_SERVER,
            IID_PPV_ARGS(decoder.GetAddressOf()))) ||
            FAILED(decoder->Initialize(stream.Get(), WICDecodeMetadataCacheOnDemand)) ||
            FAILED(decoder->GetFrame(0, frame.GetAddressOf())) ||
            FAILED(frame->GetSize(&w, &h)) || w != next.width || h != next.height ||
            FAILED(WICConvertBitmapSource(GUID_WICPixelFormat32bppBGR, frame.Get(), source.GetAddressOf())))
            return false;

        const UINT bytes = w * h * 4;
        next.pixels.reset(new (std::nothrow) BYTE[bytes]);
        if (!next.pixels || FAILED(source->CopyPixels(nullptr, w * 4, bytes, next.pixels.get())))
            return false;
        next.mode = data[0];
        current = std::move(next);
        return true;
    }

    void load_default()
    {
        current = Picture{};
        PWSTR folder = nullptr;
        const HRESULT hr = SHGetKnownFolderPath(FOLDERID_LocalAppData, 0, nullptr, &folder);
        std::wstring path = SUCCEEDED(hr) ? folder : L"";
        CoTaskMemFree(folder);
        if (path.empty())
            return;
        path += L"\\RustDesk\\privacy-screen.bin";
        HANDLE file = CreateFileW(path.c_str(), GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_DELETE,
            nullptr, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, nullptr);
        if (file == INVALID_HANDLE_VALUE)
            return;

        LARGE_INTEGER size;
        if (GetFileSizeEx(file, &size) && size.QuadPart > 1 && size.QuadPart <= max_payload)
        {
            std::unique_ptr<BYTE[]> data(new (std::nothrow) BYTE[size.LowPart]);
            DWORD read = 0;
            if (data && ReadFile(file, data.get(), size.LowPart, &read, nullptr) && read == size.LowPart)
                update(data.get(), read);
        }
        CloseHandle(file);
    }

    void redraw()
    {
        for (HWND hwnd : g_hwnds)
            RedrawWindow(hwnd, nullptr, nullptr, RDW_INVALIDATE | RDW_UPDATENOW);
    }

    void cancel_upload()
    {
        if (upload_timer)
        {
            KillTimer(nullptr, upload_timer);
            upload_timer = 0;
        }
    }

    void __stdcall check_upload(HWND, UINT, UINT_PTR id, DWORD)
    {
        // KillTimer doesn't remove queued callbacks, and timer IDs can be reused.
        if (id != upload_timer || GetTickCount64() < upload_deadline)
            return;
        cancel_upload();
        load_default();
        redraw();
    }

    void begin_show(WPARAM expect_upload)
    {
        // The controller posts SHOW to every monitor for a single activation.
        if (g_privacy_windows_visible)
            return;
        if (expect_upload == 1)
        {
            // A thread timer survives monitor removal and window recreation.
            upload_deadline = GetTickCount64() + 35000;
            upload_timer = SetTimer(nullptr, 0, 1000, check_upload);
            if (upload_timer)
                return;
            DebugLogLastError(_T("SetTimer privacy upload"));
        }
        load_default();
    }

    bool prepare(HWND hwnd)
    {
        // A hidden layered window can retain its last surface. Don't expose it
        // until the first synchronous WM_PAINT has replaced the entire client.
        if (SetLayeredWindowAttributes(hwnd, 0, 0, LWA_ALPHA))
            return true;
        DebugLogLastError(_T("Prepare privacy window"));
        return false;
    }

    void present(HWND hwnd)
    {
        if (!RedrawWindow(hwnd, nullptr, nullptr, RDW_INVALIDATE | RDW_UPDATENOW | RDW_NOERASE) ||
            !SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA))
        {
            DebugLogLastError(_T("Present privacy window"));
            ShowWindow(hwnd, SW_HIDE);
        }
    }

    void after_hide()
    {
        cancel_upload();
        current = Picture{};
    }

    LRESULT receive(HWND hwnd, const COPYDATASTRUCT* message)
    {
        if (!g_privacy_windows_visible || !IsWindowVisible(hwnd) || !message ||
            message->dwData != 0x52535031 || !message->lpData)
            return FALSE;
        const auto data = static_cast<const BYTE*>(message->lpData);
        const bool reset = message->cbData == 1 && data[0] == 255;
        const bool accepted = reset || update(data, message->cbData);
        if (!accepted && !upload_timer)
            return FALSE;
        cancel_upload();
        if (reset || !accepted)
            load_default();
        redraw();
        return accepted;
    }

    bool paint(HWND hwnd, HDC dc)
    {
        RECT client;
        if (!current.pixels && !upload_timer)
            return false;
        if (!GetClientRect(hwnd, &client))
            return true;
        const auto black = static_cast<HBRUSH>(GetStockObject(BLACK_BRUSH));
        FillRect(dc, &client, black);
        if (current.pixels)
        {
            using namespace Gdiplus;
            Bitmap image(current.width, current.height, current.width * 4, PixelFormat32bppRGB, current.pixels.get());
            Graphics graphics(dc);
            const REAL w = static_cast<REAL>(client.right), h = static_cast<REAL>(client.bottom);
            const REAL iw = static_cast<REAL>(current.width), ih = static_cast<REAL>(current.height);
            RectF dest(0, 0, w, h), src(0, 0, iw, ih);
            if (current.mode == 0 && w > 0 && h > 0)
            {
                const REAL scale = (std::min)(iw / w, ih / h);
                src = RectF((iw - w * scale) / 2, (ih - h * scale) / 2, w * scale, h * scale);
            }
            else if (current.mode == 1)
            {
                const REAL scale = (std::min)(w / iw, h / ih);
                dest = RectF((w - iw * scale) / 2, (h - ih * scale) / 2, iw * scale, ih * scale);
            }
            graphics.DrawImage(&image, dest, src.X, src.Y, src.Width, src.Height, UnitPixel);
        }

        constexpr auto text = L"RustDesk  \u00b7  Remote session  \u00b7  Ctrl+P to exit privacy mode";
        const int dpi = GetDeviceCaps(dc, LOGPIXELSY);
        HFONT font = CreateFontW(-MulDiv(11, dpi, 72), 0, 0, 0, FW_MEDIUM, FALSE, FALSE, FALSE,
            DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, DEFAULT_QUALITY, DEFAULT_PITCH, L"Segoe UI");
        auto old = SelectObject(dc, font ? font : GetStockObject(DEFAULT_GUI_FONT));
        RECT label = { 0, 0, client.right - 32, 0 };
        const UINT flags = DT_CENTER | DT_WORDBREAK | DT_NOPREFIX;
        DrawTextW(dc, text, -1, &label, flags | DT_CALCRECT);
        OffsetRect(&label, (client.right - label.right) / 2, client.bottom - label.bottom - 20);
        RECT background = label;
        InflateRect(&background, 12, 6);
        FillRect(dc, &background, black);
        SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, RGB(255, 255, 255));
        DrawTextW(dc, text, -1, &label, flags);
        SelectObject(dc, old);
        if (font)
            DeleteObject(font);
        return true;
    }
}
