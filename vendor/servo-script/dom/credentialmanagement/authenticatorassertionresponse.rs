/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use js::typedarray::HeapArrayBuffer;
use script_bindings::codegen::GenericBindings::PublicKeyCredentialBinding::AuthenticatorAssertionResponseMethods;
use script_bindings::reflector::reflect_dom_object;
use script_bindings::trace::RootedTraceableBox;
use serde_json::json;
use servo_constellation_traits::PasskeySignature;

use crate::dom::bindings::codegen::DomTypeHolder::DomTypeHolder;
use crate::dom::bindings::root::DomRoot;
use crate::dom::credentialmanagement::authenticatorresponse::{AuthenticatorResponse, Bytes};
use crate::dom::globalscope::GlobalScope;

/// <https://www.w3.org/TR/webauthn-3/#iface-authenticatorassertionresponse>
#[dom_struct]
pub(crate) struct AuthenticatorAssertionResponse {
    response: AuthenticatorResponse,
    authenticator_data: Bytes,
    signature: Bytes,
    user_handle: Bytes,
}

impl AuthenticatorAssertionResponse {
    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        client_data: Vec<u8>,
        signature: PasskeySignature,
    ) -> DomRoot<Self> {
        let response = Self {
            response: AuthenticatorResponse::new_inherited(client_data),
            authenticator_data: Bytes::new(signature.authenticator_data),
            signature: Bytes::new(signature.signature),
            user_handle: Bytes::new(signature.user_handle),
        };
        reflect_dom_object(cx, Box::new(response), global)
    }

    pub(crate) fn json(&self) -> serde_json::Value {
        json!({
            "clientDataJSON": self.response.client_data().text(),
            "authenticatorData": self.authenticator_data.text(),
            "signature": self.signature.text(),
            "userHandle": self.user_handle.text(),
        })
    }
}

impl AuthenticatorAssertionResponseMethods<DomTypeHolder> for AuthenticatorAssertionResponse {
    /// <https://www.w3.org/TR/webauthn-3/#dom-authenticatorassertionresponse-authenticatordata>
    fn AuthenticatorData(&self, cx: &mut JSContext) -> RootedTraceableBox<HeapArrayBuffer> {
        self.authenticator_data.buffer(cx)
    }

    /// <https://www.w3.org/TR/webauthn-3/#dom-authenticatorassertionresponse-signature>
    fn Signature(&self, cx: &mut JSContext) -> RootedTraceableBox<HeapArrayBuffer> {
        self.signature.buffer(cx)
    }

    /// <https://www.w3.org/TR/webauthn-3/#dom-authenticatorassertionresponse-userhandle>
    fn GetUserHandle(&self, cx: &mut JSContext) -> Option<RootedTraceableBox<HeapArrayBuffer>> {
        Some(self.user_handle.buffer(cx))
    }
}
