/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

use std::marker::PhantomData;
use std::mem::{align_of, offset_of, size_of};

use crate::context::JSContext;
use crate::jsapi::mozilla::Utf8Unit;
use crate::jsapi::{
    already_AddRefed, JSContext as RawJSContext, ReadOnlyCompileOptions, SourceText,
    Stencil as RawStencil,
};
use crate::rust::{transform_str_to_source_text, Stencil};

unsafe extern "C" {
    fn RustyBrowser_CompileModuleScriptToStencil(
        cx: *mut RawJSContext,
        options: *const ReadOnlyCompileOptions,
        source: *mut SourceText<Utf8Unit>,
    ) -> *mut RawStencil;
}

// module_stencil.cpp declares these again. The bindings here were made from the engine's headers,
// so a change in the engine stops the build.
const _: unsafe extern "C" fn(
    *mut RawJSContext,
    *const ReadOnlyCompileOptions,
    *mut SourceText<Utf8Unit>,
) -> already_AddRefed<RawStencil> = crate::jsapi::CompileModuleScriptToStencil;
const _: () = assert!(
    size_of::<already_AddRefed<RawStencil>>() == size_of::<*mut RawStencil>()
        && align_of::<already_AddRefed<RawStencil>>() == align_of::<*mut RawStencil>()
        && offset_of!(already_AddRefed<RawStencil>, mRawPtr) == 0
);

/// A module in the form that can be instantiated many times. It's null if there is an error, which
/// is then the pending exception.
pub fn compile_module_to_stencil(
    cx: &mut JSContext,
    options: &ReadOnlyCompileOptions,
    source: &str,
) -> Stencil {
    let mut source = transform_str_to_source_text(source);
    unsafe {
        Stencil::from_raw(already_AddRefed {
            _phantom_0: PhantomData,
            mRawPtr: RustyBrowser_CompileModuleScriptToStencil(cx.raw_cx(), options, &mut source),
        })
    }
}
