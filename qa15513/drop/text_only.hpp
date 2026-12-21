#pragma once

#include <ole2.h>
#include <cstring>
#include <string>

// Shell data objects can advertise CF_HDROP even when populated only with text.
class TextOnly final : public IDataObject {
 public:
  explicit TextOnly(const wchar_t* text) : text_(text) {}

  HRESULT QueryInterface(REFIID iid, void** out) override {
    if (!out) return E_POINTER;
    *out = nullptr;
    if (iid != IID_IUnknown && iid != IID_IDataObject) return E_NOINTERFACE;
    *out = static_cast<IDataObject*>(this);
    AddRef();
    return S_OK;
  }
  ULONG AddRef() override { return InterlockedIncrement(&refs_); }
  ULONG Release() override {
    const LONG count = InterlockedDecrement(&refs_);
    if (!count) delete this;
    return count;
  }
  HRESULT QueryGetData(FORMATETC* format) override {
    if (!format) return E_POINTER;
    if (format->cfFormat != CF_UNICODETEXT) return DV_E_FORMATETC;
    if (!(format->tymed & TYMED_HGLOBAL)) return DV_E_TYMED;
    if (format->dwAspect != DVASPECT_CONTENT) return DV_E_DVASPECT;
    return format->lindex == -1 ? S_OK : DV_E_LINDEX;
  }
  HRESULT GetData(FORMATETC* format, STGMEDIUM* storage) override {
    if (!storage) return E_POINTER;
    *storage = {};
    const HRESULT hr = QueryGetData(format);
    if (FAILED(hr)) return hr;
    const size_t bytes = (text_.size() + 1) * sizeof(wchar_t);
    HGLOBAL memory = GlobalAlloc(GMEM_MOVEABLE, bytes);
    if (!memory) return E_OUTOFMEMORY;
    void* buffer = GlobalLock(memory);
    if (!buffer) {
      GlobalFree(memory);
      return E_OUTOFMEMORY;
    }
    std::memcpy(buffer, text_.c_str(), bytes);
    GlobalUnlock(memory);
    storage->tymed = TYMED_HGLOBAL;
    storage->hGlobal = memory;
    return S_OK;
  }
  HRESULT GetDataHere(FORMATETC*, STGMEDIUM*) override { return E_NOTIMPL; }
  HRESULT GetCanonicalFormatEtc(FORMATETC*, FORMATETC*) override { return E_NOTIMPL; }
  HRESULT SetData(FORMATETC*, STGMEDIUM*, BOOL) override { return E_NOTIMPL; }
  HRESULT EnumFormatEtc(DWORD, IEnumFORMATETC**) override { return E_NOTIMPL; }
  HRESULT DAdvise(FORMATETC*, DWORD, IAdviseSink*, DWORD*) override {
    return OLE_E_ADVISENOTSUPPORTED;
  }
  HRESULT DUnadvise(DWORD) override { return OLE_E_ADVISENOTSUPPORTED; }
  HRESULT EnumDAdvise(IEnumSTATDATA**) override { return OLE_E_ADVISENOTSUPPORTED; }

 private:
  LONG refs_ = 1;
  std::wstring text_;
};
