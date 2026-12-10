#include "session.hpp"
#include <chrono>
#include <cstddef>
#include <cstring>
#include <limits>
#include <new>

namespace rd_drag {
HRESULT Session::read(ULONG index, uint64_t offset, BYTE *buffer, ULONG length) {
    if (!dropping || stopped) return STG_E_ACCESSDENIED;
    std::unique_lock<std::mutex> lock(mutex);
    if (!++sequence) ++sequence;
    waiting = sequence;
    destination = buffer;
    wanted = length;
    reply_ok = false;
    lock.unlock();
    notify(ctx, RD_DRAG_READ, index, sequence, offset, length, nullptr);
    lock.lock();
    supplied.wait_for(lock, std::chrono::seconds(30), [&] { return !waiting || stopped; });
    waiting = 0;
    destination = nullptr;
    activity = GetTickCount64();
    if (stopped) return E_ABORT;
    if (!reply_ok) {
        failure = "File data unavailable, truncated or timed out";
        stopped = true;
        return STG_E_READFAULT;
    }
    return S_OK;
}

class Stream final : public IStream {
    LONG refs = 1;
    std::shared_ptr<Session> s;
    ULONG index;
    uint64_t position;
public:
    Stream(const std::shared_ptr<Session>& session, ULONG i, uint64_t pos = 0)
        : s(session), index(i), position(pos) { ++s->streams; }
    ~Stream() { --s->streams; }
    ULONG STDMETHODCALLTYPE AddRef() override { return InterlockedIncrement(&refs); }
    ULONG STDMETHODCALLTYPE Release() override {
        ULONG n = InterlockedDecrement(&refs); if (!n) delete this; return n;
    }
    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID iid, void **out) override {
        if (!out) return E_POINTER;
        *out = nullptr;
        if (iid != IID_IUnknown && iid != IID_ISequentialStream && iid != IID_IStream) return E_NOINTERFACE;
        *out = static_cast<IStream*>(this); AddRef(); return S_OK;
    }
    HRESULT STDMETHODCALLTYPE Read(void *buffer, ULONG count, ULONG *read) override {
        if (read) *read = 0;
        if (!buffer && count) return STG_E_INVALIDPOINTER;
        if (s->stopped) return E_ABORT;
        // A target may inspect FILECONTENTS in DragEnter. Do not ask the peer for
        // bytes (or block the modal drag loop awaiting a future Drop) at hover.
        if (!s->dropping && count) return STG_E_ACCESSDENIED;
        uint64_t size = s->entries[index].size;
        ULONG done = 0;
        while (done < count && position < size) {
            ULONG n = static_cast<ULONG>(std::min<uint64_t>(size-position, std::min(chunk_limit, count-done)));
            HRESULT hr = s->read(index, position, static_cast<BYTE*>(buffer)+done, n);
            if (FAILED(hr)) return hr;
            position += n; done += n;
            if (read) *read = done;
        }
        return done == count ? S_OK : S_FALSE;
    }
    HRESULT STDMETHODCALLTYPE Seek(LARGE_INTEGER move, DWORD origin, ULARGE_INTEGER *out) override {
        uint64_t base;
        switch (origin) {
        case STREAM_SEEK_SET: base = 0; break;
        case STREAM_SEEK_CUR: base = position; break;
        case STREAM_SEEK_END: base = s->entries[index].size; break;
        default: return STG_E_INVALIDFUNCTION;
        }
        uint64_t delta = static_cast<uint64_t>(move.QuadPart);
        if (move.QuadPart < 0 ? (0-delta > base) : (delta > UINT64_MAX-base)) return STG_E_INVALIDFUNCTION;
        position = base + delta;
        if (out) out->QuadPart = position;
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE CopyTo(IStream *target, ULARGE_INTEGER count, ULARGE_INTEGER *read, ULARGE_INTEGER *written) override {
        if (read) read->QuadPart = 0;
        if (written) written->QuadPart = 0;
        if (!target) return STG_E_INVALIDPOINTER;
        BYTE buffer[32768];
        while (count.QuadPart) {
            ULONG n = 0, w = 0;
            HRESULT hr = Read(buffer, static_cast<ULONG>(std::min<uint64_t>(count.QuadPart, sizeof(buffer))), &n);
            if (read) read->QuadPart += n;
            if (FAILED(hr)) return hr;
            if (!n) break;
            hr = target->Write(buffer, n, &w);
            if (written) written->QuadPart += w;
            if (FAILED(hr) || w != n) {
                s->failure = "Drop target could not write the file";
                return FAILED(hr) ? hr : STG_E_WRITEFAULT;
            }
            count.QuadPart -= n;
        }
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE Stat(STATSTG *out, DWORD flags) override {
        if (!out) return STG_E_INVALIDPOINTER;
        *out = {}; out->type = STGTY_STREAM; out->cbSize.QuadPart = s->entries[index].size;
        if (!(flags & STATFLAG_NONAME)) {
            auto& name = s->entries[index].name;
            size_t bytes = (name.size()+1)*sizeof(wchar_t);
            out->pwcsName = static_cast<wchar_t*>(CoTaskMemAlloc(bytes));
            if (!out->pwcsName) return E_OUTOFMEMORY;
            memcpy(out->pwcsName, name.c_str(), bytes);
        }
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE Clone(IStream **out) override {
        if (!out) return E_POINTER;
        *out = new(std::nothrow) Stream(s, index, position);
        return *out ? S_OK : E_OUTOFMEMORY;
    }
    HRESULT STDMETHODCALLTYPE Write(const void*, ULONG, ULONG *n) override { if (n) *n=0; return STG_E_ACCESSDENIED; }
    HRESULT STDMETHODCALLTYPE SetSize(ULARGE_INTEGER) override { return STG_E_ACCESSDENIED; }
    HRESULT STDMETHODCALLTYPE Commit(DWORD) override { return S_OK; }
    HRESULT STDMETHODCALLTYPE Revert() override { return STG_E_INVALIDFUNCTION; }
    HRESULT STDMETHODCALLTYPE LockRegion(ULARGE_INTEGER, ULARGE_INTEGER, DWORD) override { return STG_E_INVALIDFUNCTION; }
    HRESULT STDMETHODCALLTYPE UnlockRegion(ULARGE_INTEGER, ULARGE_INTEGER, DWORD) override { return STG_E_INVALIDFUNCTION; }
};

class Data final : public IDataObject, public IDataObjectAsyncCapability {
    LONG refs = 1;
    std::shared_ptr<Session> s;
public:
    explicit Data(const std::shared_ptr<Session>& session) : s(session) { s->data_alive = true; }
    ~Data() { s->data_alive = false; }
    ULONG STDMETHODCALLTYPE AddRef() override { return InterlockedIncrement(&refs); }
    ULONG STDMETHODCALLTYPE Release() override {
        ULONG n = InterlockedDecrement(&refs); if (!n) delete this; return n;
    }
    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID iid, void **out) override {
        if (!out) return E_POINTER;
        *out = nullptr;
        if (iid == IID_IUnknown || iid == IID_IDataObject) *out = static_cast<IDataObject*>(this);
        else if (iid == IID_IDataObjectAsyncCapability) *out = static_cast<IDataObjectAsyncCapability*>(this);
        else return E_NOINTERFACE;
        AddRef(); return S_OK;
    }
    HRESULT STDMETHODCALLTYPE QueryGetData(FORMATETC *f) override {
        if (!f) return E_POINTER;
        if (f->dwAspect != DVASPECT_CONTENT) return DV_E_DVASPECT;
        if (f->cfFormat == s->descriptor) {
            if (f->lindex != -1) return DV_E_LINDEX;
            return f->tymed & TYMED_HGLOBAL ? S_OK : DV_E_TYMED;
        }
        if (f->cfFormat != s->contents) return DV_E_FORMATETC;
        if (f->lindex < 0 || static_cast<size_t>(f->lindex) >= s->entries.size() || s->entries[f->lindex].directory) return DV_E_LINDEX;
        return f->tymed & TYMED_ISTREAM ? S_OK : DV_E_TYMED;
    }
    HRESULT STDMETHODCALLTYPE GetData(FORMATETC *f, STGMEDIUM *out) override {
        if (!out) return E_POINTER;
        *out = {};
        HRESULT hr = QueryGetData(f); if (FAILED(hr)) return hr;
        if (s->stopped) return E_ABORT;
        s->activity = GetTickCount64();
        if (f->cfFormat == s->contents) {
            out->pstm = new(std::nothrow) Stream(s, f->lindex);
            if (!out->pstm) return E_OUTOFMEMORY;
            out->tymed = TYMED_ISTREAM;
        } else {
            auto mem = GlobalAlloc(GHND, offsetof(FILEGROUPDESCRIPTORW, fgd) + s->entries.size()*sizeof(FILEDESCRIPTORW));
            if (!mem) return E_OUTOFMEMORY;
            auto group = static_cast<FILEGROUPDESCRIPTORW*>(GlobalLock(mem));
            if (!group) { GlobalFree(mem); return E_OUTOFMEMORY; }
            group->cItems = static_cast<UINT>(s->entries.size());
            for (UINT i=0; i<group->cItems; ++i) {
                auto& fd = group->fgd[i]; auto& e = s->entries[i];
                fd.dwFlags = FD_ATTRIBUTES | FD_UNICODE;
                fd.dwFileAttributes = e.directory ? FILE_ATTRIBUTE_DIRECTORY : FILE_ATTRIBUTE_NORMAL;
                if (!e.directory) {
                    fd.dwFlags |= FD_FILESIZE;
                    fd.nFileSizeHigh = static_cast<DWORD>(e.size >> 32); fd.nFileSizeLow = static_cast<DWORD>(e.size);
                }
                memcpy(fd.cFileName, e.name.c_str(), (e.name.size()+1)*sizeof(wchar_t));
            }
            GlobalUnlock(mem); out->tymed = TYMED_HGLOBAL; out->hGlobal = mem;
        }
        s->extracted = true;
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE EnumFormatEtc(DWORD dir, IEnumFORMATETC **out) override {
        if (!out) return E_POINTER;
        *out = nullptr; if (dir != DATADIR_GET) return E_NOTIMPL;
        FORMATETC formats[] = {{s->descriptor,nullptr,DVASPECT_CONTENT,-1,TYMED_HGLOBAL},
                               {s->contents,nullptr,DVASPECT_CONTENT,0,TYMED_ISTREAM}};
        auto file = std::find_if(s->entries.begin(), s->entries.end(), [](const Entry& e){return !e.directory;});
        formats[1].lindex = static_cast<LONG>(file-s->entries.begin());
        return SHCreateStdEnumFmtEtc(file==s->entries.end()?1:2, formats, out);
    }
    HRESULT STDMETHODCALLTYPE SetData(FORMATETC *f, STGMEDIUM *medium, BOOL own) override {
        if (!f || !medium) return E_POINTER;
        if (f->cfFormat != s->performed && f->cfFormat != s->logical && f->cfFormat != s->pasted) return DV_E_FORMATETC;
        if (medium->tymed != TYMED_HGLOBAL || GlobalSize(medium->hGlobal) < sizeof(DWORD)) return DV_E_TYMED;
        auto effect = static_cast<DWORD*>(GlobalLock(medium->hGlobal)); if (!effect) return STG_E_READFAULT;
        if (s->dropping) {
            if (*effect & DROPEFFECT_COPY) s->success_report = true;
            else s->failure = "Drop target did not complete a copy";
        }
        GlobalUnlock(medium->hGlobal);
        if (own) ReleaseStgMedium(medium);
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE SetAsyncMode(BOOL enabled) override { s->async_mode = !!enabled; return S_OK; }
    HRESULT STDMETHODCALLTYPE GetAsyncMode(BOOL *out) override { if (!out) return E_POINTER; *out = s->async_mode; return S_OK; }
    HRESULT STDMETHODCALLTYPE StartOperation(IBindCtx*) override {
        if (s->stopped || !s->dropping || !s->async_mode || s->in_operation) return E_UNEXPECTED;
        s->in_operation = true; return S_OK;
    }
    HRESULT STDMETHODCALLTYPE InOperation(BOOL *out) override { if (!out) return E_POINTER; *out=s->in_operation; return S_OK; }
    HRESULT STDMETHODCALLTYPE EndOperation(HRESULT result, IBindCtx*, DWORD effects) override {
        if (!s->in_operation) return E_UNEXPECTED;
        s->in_operation = false; s->ended_operation = true;
        if (result != S_OK || !(effects & DROPEFFECT_COPY)) s->failure = "Asynchronous target did not complete the copy";
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE GetDataHere(FORMATETC*, STGMEDIUM*) override { return E_NOTIMPL; }
    HRESULT STDMETHODCALLTYPE GetCanonicalFormatEtc(FORMATETC*, FORMATETC *out) override { if (out) out->ptd=nullptr; return E_NOTIMPL; }
    HRESULT STDMETHODCALLTYPE DAdvise(FORMATETC*, DWORD, IAdviseSink*, DWORD*) override { return OLE_E_ADVISENOTSUPPORTED; }
    HRESULT STDMETHODCALLTYPE DUnadvise(DWORD) override { return OLE_E_ADVISENOTSUPPORTED; }
    HRESULT STDMETHODCALLTYPE EnumDAdvise(IEnumSTATDATA**) override { return OLE_E_ADVISENOTSUPPORTED; }
};
IDataObject *make_data(const std::shared_ptr<Session>& s) { return new(std::nothrow) Data(s); }
} // namespace rd_drag
