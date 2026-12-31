/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use base64::Engine as _;
use base64::prelude::BASE64_URL_SAFE_NO_PAD;
use dom_struct::dom_struct;
use js::context::JSContext;
use js::typedarray::{ArrayBufferU8, HeapArrayBuffer};
use script_bindings::codegen::GenericBindings::PublicKeyCredentialBinding::AuthenticatorResponseMethods;
use script_bindings::reflector::Reflector;
use script_bindings::trace::RootedTraceableBox;

use crate::dom::bindings::buffer_source::HeapBufferSource;
use crate::dom::bindings::codegen::DomTypeHolder::DomTypeHolder;

/// Bytes that the page always gets in the same `ArrayBuffer`.
#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
pub(crate) struct Bytes {
    bytes: Vec<u8>,
    #[ignore_malloc_size_of = "mozjs"]
    buffer: HeapBufferSource<ArrayBufferU8>,
}

impl Bytes {
    pub(crate) fn new(bytes: Vec<u8>) -> Self {
        Self {
            bytes,
            buffer: HeapBufferSource::default(),
        }
    }

    pub(crate) fn text(&self) -> String {
        BASE64_URL_SAFE_NO_PAD.encode(&self.bytes)
    }

    pub(crate) fn buffer(&self, cx: &mut JSContext) -> RootedTraceableBox<HeapArrayBuffer> {
        if !self.buffer.is_initialized() {
            self.buffer
                .set_data(cx, &self.bytes)
                .expect("There is no memory for a buffer");
        }
        self.buffer
            .get_typed_array()
            .expect("It was made as an ArrayBuffer")
    }
}

/// <https://www.w3.org/TR/webauthn-3/#iface-authenticatorresponse>
#[dom_struct]
pub(crate) struct AuthenticatorResponse {
    reflector_: Reflector,
    client_data: Bytes,
}

impl AuthenticatorResponse {
    pub(crate) fn new_inherited(client_data: Vec<u8>) -> Self {
        Self {
            reflector_: Reflector::new(),
            client_data: Bytes::new(client_data),
        }
    }

    pub(crate) fn client_data(&self) -> &Bytes {
        &self.client_data
    }
}

impl AuthenticatorResponseMethods<DomTypeHolder> for AuthenticatorResponse {
    /// <https://www.w3.org/TR/webauthn-3/#dom-authenticatorresponse-clientdatajson>
    fn ClientDataJSON(&self, cx: &mut JSContext) -> RootedTraceableBox<HeapArrayBuffer> {
        self.client_data.buffer(cx)
    }
}
