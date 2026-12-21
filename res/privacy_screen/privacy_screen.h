#pragma once

#include <cstring>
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
    } local_picture, controller_picture;

    constexpr auto painted_owner = "RustDesk.Privacy.PaintedOwner.2";
    DWORD owner = 0;
    HWND painted = nullptr;
    bool picture_drawn = false;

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

    bool update(Picture& target, const BYTE* data, DWORD size)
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
        target = std::move(next);
        return true;
    }

    bool repaint(HWND hwnd)
    {
        // RedrawWindow alone doesn't establish that WM_PAINT drew the client.
        painted = nullptr;
        return RedrawWindow(hwnd, nullptr, nullptr, RDW_INVALIDATE | RDW_UPDATENOW | RDW_NOERASE)
            && painted == hwnd;
    }

    bool redraw()
    {
        bool complete = !g_hwnds.empty();
        for (HWND hwnd : g_hwnds)
        {
            if (!IsWindowVisible(hwnd) || !repaint(hwnd) || !picture_drawn)
                complete = false;
        }
        return complete;
    }

    void after_hide()
    {
        owner = 0;
        local_picture = Picture{};
        controller_picture = Picture{};
        for (HWND hwnd : g_hwnds)
            RemovePropA(hwnd, painted_owner);
    }

    void begin_show(WPARAM requested_owner)
    {
        // The controller posts SHOW to every monitor for a single activation.
        if (owner == static_cast<DWORD>(requested_owner) && g_privacy_windows_visible)
            return;
        owner = static_cast<DWORD>(requested_owner);
        local_picture = Picture{};
        controller_picture = Picture{};
        if (g_privacy_windows_visible)
            redraw();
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
        if (!repaint(hwnd) ||
            !SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA))
        {
            DebugLogLastError(_T("Present privacy window"));
            ShowWindow(hwnd, SW_HIDE);
        }
    }

    LRESULT receive(HWND hwnd, const COPYDATASTRUCT* message)
    {
        if (!owner || !g_privacy_windows_visible || !IsWindowVisible(hwnd) || !message ||
            !message->lpData || message->cbData < sizeof(DWORD) || message->cbData > max_payload + sizeof(DWORD) ||
            (message->dwData != 0x52535032 && message->dwData != 0x52535033))
            return FALSE;
        const auto data = static_cast<const BYTE*>(message->lpData);
        DWORD requested_owner;
        std::memcpy(&requested_owner, data, sizeof(requested_owner));
        if (requested_owner != owner)
            return FALSE;

        const bool local = message->dwData == 0x52535033;
        auto& target = local ? local_picture : controller_picture;
        const DWORD size = message->cbData - static_cast<DWORD>(sizeof(requested_owner));
        target = Picture{};
        const bool decoded = !size || update(target, data + sizeof(requested_owner), size);
        if (local && controller_picture.pixels)
            return 4; // The controller image remains selected, even for a late CM reply.
        const bool complete = redraw();
        if (!decoded)
            return 2;
        if (!complete)
        {
            // Do not leave a partial update across monitors. Keep the opaque
            // base and repaint the next available source on every monitor.
            target = Picture{};
            redraw();
            return 3;
        }
        return 1;
    }

    bool draw_picture(HDC dc, const RECT& client, Gdiplus::Bitmap& image, BYTE mode)
    {
        using namespace Gdiplus;
        const REAL w = static_cast<REAL>(client.right), h = static_cast<REAL>(client.bottom);
        const REAL iw = static_cast<REAL>(image.GetWidth()), ih = static_cast<REAL>(image.GetHeight());
        if (iw <= 0 || ih <= 0)
            return false;
        RectF dest(0, 0, w, h), src(0, 0, iw, ih);
        if (mode == 0)
        {
            const REAL scale = (std::min)(iw / w, ih / h);
            src = RectF((iw - w * scale) / 2, (ih - h * scale) / 2, w * scale, h * scale);
        }
        else if (mode == 1)
        {
            const REAL scale = (std::min)(w / iw, h / ih);
            dest = RectF((w - iw * scale) / 2, (h - ih * scale) / 2, iw * scale, ih * scale);
        }
        Graphics graphics(dc);
        return graphics.GetLastStatus() == Ok &&
            graphics.DrawImage(&image, dest, src.X, src.Y, src.Width, src.Height, UnitPixel) == Ok;
    }

    bool paint(HWND hwnd, HDC dc)
    {
        if (!owner)
            return false;
        RECT client;
        const auto black = static_cast<HBRUSH>(GetStockObject(BLACK_BRUSH));
        if (!GetClientRect(hwnd, &client) || client.right <= 0 || client.bottom <= 0 ||
            !FillRect(dc, &client, black))
        {
            RemovePropA(hwnd, painted_owner);
            return true;
        }
        const auto& current = controller_picture.pixels ? controller_picture : local_picture;
        if (current.pixels)
        {
            Gdiplus::Bitmap image(current.width, current.height, current.width * 4,
                PixelFormat32bppRGB, current.pixels.get());
            picture_drawn = image.GetLastStatus() == Gdiplus::Ok && draw_picture(dc, client, image, current.mode);
        }
        else
        {
            auto bitmap = g_bitmapLoader.GetBitmap();
            picture_drawn = bitmap && draw_picture(dc, client, *bitmap, 1);
        }

        constexpr auto text = L"RustDesk  \u00b7  Remote session  \u00b7  Press Ctrl+Shift+P to exit privacy mode";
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
        if (GdiFlush() && SetPropA(hwnd, painted_owner, reinterpret_cast<HANDLE>(static_cast<UINT_PTR>(owner))))
            painted = hwnd;
        else
            RemovePropA(hwnd, painted_owner);
        return true;
    }
}
