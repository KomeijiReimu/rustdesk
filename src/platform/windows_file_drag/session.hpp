#pragma once

#define NOMINMAX
#include <windows.h>
#include <shlobj.h>
#include <shldisp.h>
#include <algorithm>
#include <atomic>
#include <condition_variable>
#include <memory>
#include <mutex>
#include <string>
#include <vector>
#include "../windows_file_drag.h"

namespace rd_drag {
constexpr ULONG chunk_limit = 256 * 1024;
struct Entry {
    std::wstring name;
    uint64_t size;
    bool directory;
};

struct Session {
    std::vector<Entry> entries;
    void *ctx;
    RdDragNotify notify;
    RdDragFree release;
    ULONG_PTR input_tag = 0;
    HANDLE reservation = nullptr;
    ~Session() { if (reservation) CloseHandle(reservation); }

    // Command and reply mailbox. Network threads never call COM or wait on the STA.
    std::mutex mutex;
    std::condition_variable supplied;
    POINT point{}, start{};
    bool moved = true, commit = false;
    std::atomic<bool> stopped{false};
    DWORD sequence = 0, waiting = 0;
    BYTE *destination = nullptr;
    ULONG wanted = 0;
    bool reply_ok = false;

    // Everything below is used by the source STA and its marshaled OLE objects.
    HWND window = nullptr;
    CLIPFORMAT descriptor = 0, contents = 0, performed = 0, logical = 0, pasted = 0;
    std::atomic<bool> dragging{false}, returned{false}, released{false};
    POINT feedback_point{}; // protected by mutex, like point
    bool has_feedback = false;
    bool dropping = false, extracted = false, success_report = false;
    bool async_mode = true, in_operation = false, ended_operation = false;
    bool data_alive = false;
    DWORD streams = 0, integrity = 0;
    int feedback = -1;
    ULONGLONG activity = 0;
    const char *failure = nullptr;

    HRESULT read(ULONG index, uint64_t offset, BYTE *buffer, ULONG length);
};

IDataObject *make_data(const std::shared_ptr<Session>&);
} // namespace rd_drag
