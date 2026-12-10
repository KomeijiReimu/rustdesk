#ifndef RUNNER_FILE_DROP_TARGET_H_
#define RUNNER_FILE_DROP_TARGET_H_

#include <windows.h>
#include <ole2.h>

#include <cstdint>
#include <string>
#include <vector>

class FileDropEvents {
 public:
  virtual ~FileDropEvents() = default;
  virtual bool Send(const char* action, int64_t gesture, int64_t point_id,
                    POINT client, const std::vector<std::string>& paths,
                    bool need_effect) = 0;
};

// Owned by the remote engine; OLE holds a reference while registered.
class FileDropTarget final : public IDropTarget {
 public:
  FileDropTarget(HWND view, FileDropEvents* events) : view_(view), events_(events) {}
  void Detach() { events_ = nullptr; }
  void SetEffect(int64_t gesture, int64_t point_id, bool copy);
  IFACEMETHODIMP QueryInterface(REFIID iid, void** object) override;
  IFACEMETHODIMP_(ULONG) AddRef() override;
  IFACEMETHODIMP_(ULONG) Release() override;
  IFACEMETHODIMP DragEnter(IDataObject* data, DWORD keys, POINTL pt, DWORD* effect) override;
  IFACEMETHODIMP DragOver(DWORD keys, POINTL pt, DWORD* effect) override;
  IFACEMETHODIMP DragLeave() override;
  IFACEMETHODIMP Drop(IDataObject* data, DWORD keys, POINTL pt, DWORD* effect) override;

 private:
  LONG refs_ = 1;
  HWND view_;
  FileDropEvents* events_;
  int64_t gesture_ = 0;
  int64_t point_id_ = 0;
  bool copy_ = false;
  POINT point_{};
};

#endif  // RUNNER_FILE_DROP_TARGET_H_
