// Gives Rust the compiled form of a module. The engine returns it in a class, which each system
// hands over in its own way, so C++ has to make the call. It also has to call destructors.
//
// mozjs_sys comes without the engine's headers, so the names are declared here as they are in
// 153.9. A changed name or parameter fails to link, and module_stencil.rs checks the types.
// Compare already_AddRefed with mfbt/AlreadyAddRefed.h when the engine is updated.

struct JSContext;

namespace js {
namespace frontend {
struct InitialStencilAndDelazifications;
}
}  // namespace js

namespace mozilla {
union Utf8Unit;
}

// How it's returned depends on the constructors and the destructor, so they are the same as in
// the engine's release build.
template <class T>
struct already_AddRefed {
  already_AddRefed() : mRawPtr(nullptr) {}
  already_AddRefed(already_AddRefed<T>&& aOther) = default;
  ~already_AddRefed() = default;

  T* take() {
    T* rawPtr = mRawPtr;
    mRawPtr = nullptr;
    return rawPtr;
  }

 private:
  T* mRawPtr;
};

namespace JS {
class ReadOnlyCompileOptions;
template <typename Unit>
class SourceText;

struct InstantiationStorage {
  ~InstantiationStorage();
};

already_AddRefed<js::frontend::InitialStencilAndDelazifications>
CompileModuleScriptToStencil(JSContext* cx,
                             const ReadOnlyCompileOptions& options,
                             SourceText<mozilla::Utf8Unit>& srcBuf);
}  // namespace JS

extern "C" js::frontend::InitialStencilAndDelazifications*
RustyBrowser_CompileModuleScriptToStencil(
    JSContext* cx, const JS::ReadOnlyCompileOptions* options,
    JS::SourceText<mozilla::Utf8Unit>* srcBuf) {
  return JS::CompileModuleScriptToStencil(cx, *options, *srcBuf).take();
}

extern "C" void RustyBrowser_DestroyInstantiationStorage(
    JS::InstantiationStorage* storage) {
  storage->~InstantiationStorage();
}
