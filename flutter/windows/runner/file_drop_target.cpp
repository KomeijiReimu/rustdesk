#include "file_drop_target.h"

#include <shellapi.h>

#include <atomic>

namespace {
// The same runner serves every Flutter engine and HWND. A candidate becomes
// a wire offer only when Dart hit-tests a new entry into its own canvas.
std::atomic<int64_t> next_id{1};

std::vector<std::string> ReadPaths(IDataObject* data) {
  FORMATETC format{CF_HDROP, nullptr, DVASPECT_CONTENT, -1, TYMED_HGLOBAL};
  STGMEDIUM medium{};
  if (!data || FAILED(data->GetData(&format, &medium))) return {};
  std::vector<std::string> paths;
  if (medium.tymed == TYMED_HGLOBAL && medium.hGlobal) {
    HDROP drop = reinterpret_cast<HDROP>(medium.hGlobal);
    const UINT count = DragQueryFileW(drop, 0xffffffff, nullptr, 0);
    size_t total = 0;
    for (UINT i = 0; count <= 4096 && i < count; ++i) {
      const UINT len = DragQueryFileW(drop, i, nullptr, 0);
      if (!len || len > 32767) break;
      std::wstring wide(len + 1, L'\0');
      if (DragQueryFileW(drop, i, wide.data(), len + 1) != len) break;
      const int size = WideCharToMultiByte(CP_UTF8, WC_ERR_INVALID_CHARS,
          wide.data(), static_cast<int>(len), nullptr, 0, nullptr, nullptr);
      if (!size || (total += size) > 1024 * 1024) break;
      std::string path(size, '\0');
      if (!WideCharToMultiByte(CP_UTF8, WC_ERR_INVALID_CHARS, wide.data(),
          static_cast<int>(len), path.data(), size, nullptr, nullptr)) break;
      paths.push_back(std::move(path));
    }
    if (paths.size() != count) paths.clear();
  }
  ReleaseStgMedium(&medium);
  return paths;
}
}  // namespace

HRESULT FileDropTarget::QueryInterface(REFIID iid, void** object) {
  if (!object) return E_POINTER;
  *object = nullptr;
  if (iid != IID_IUnknown && iid != IID_IDropTarget) return E_NOINTERFACE;
  *object = static_cast<IDropTarget*>(this);
  AddRef();
  return S_OK;
}

ULONG FileDropTarget::AddRef() { return InterlockedIncrement(&refs_); }
ULONG FileDropTarget::Release() {
  const LONG refs = InterlockedDecrement(&refs_);
  if (!refs) delete this;
  return refs;
}

void FileDropTarget::SetEffect(int64_t gesture, int64_t point_id, bool copy) {
  if (gesture == gesture_ && point_id == point_id_) copy_ = copy;
}

HRESULT FileDropTarget::DragEnter(IDataObject* data, DWORD, POINTL pt, DWORD* effect) {
  DragLeave();
  const bool allowed = (*effect & DROPEFFECT_COPY) != 0;
  *effect = DROPEFFECT_NONE;
  point_ = {pt.x, pt.y};
  if (!allowed || !events_ || !ScreenToClient(view_, &point_)) return S_OK;
  auto paths = ReadPaths(data);
  if (paths.empty() || !events_) return S_OK;
  gesture_ = point_id_ = next_id++;
  copy_ = events_->Send("enter", gesture_, point_id_, point_, paths, true);
  *effect = copy_ ? DROPEFFECT_COPY : DROPEFFECT_NONE;
  return S_OK;
}

HRESULT FileDropTarget::DragOver(DWORD, POINTL pt, DWORD* effect) {
  POINT point{pt.x, pt.y};
  if (!gesture_ || !events_ || !ScreenToClient(view_, &point)) {
    *effect = DROPEFFECT_NONE;
    return S_OK;
  }
  if (point.x != point_.x || point.y != point_.y) {
    point_ = point;
    point_id_ = next_id++;
    copy_ = events_->Send("over", gesture_, point_id_, point_, {}, true);
  }
  *effect &= copy_ ? DROPEFFECT_COPY : DROPEFFECT_NONE;
  return S_OK;
}

HRESULT FileDropTarget::DragLeave() {
  if (gesture_ && events_) events_->Send("leave", gesture_, point_id_, point_, {}, false);
  gesture_ = point_id_ = 0;
  copy_ = false;
  return S_OK;
}

HRESULT FileDropTarget::Drop(IDataObject* data, DWORD, POINTL pt, DWORD* effect) {
  const bool allowed = (*effect & DROPEFFECT_COPY) != 0;
  *effect = DROPEFFECT_NONE;
  POINT point{pt.x, pt.y};
  const auto gesture = gesture_;
  if (gesture && data && allowed && events_ && ScreenToClient(view_, &point)) {
    point_id_ = next_id++;
    const auto id = point_id_;
    if (events_->Send("probe", gesture, id, point, {}, true) && events_ && gesture_ == gesture && point_id_ == id) {
      events_->Send("commit", gesture, id, point, {}, false);
      *effect = DROPEFFECT_COPY;
    }
  }
  if (gesture == gesture_) DragLeave();
  return S_OK;
}
