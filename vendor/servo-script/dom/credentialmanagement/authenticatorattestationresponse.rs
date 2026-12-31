/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use js::typedarray::HeapArrayBuffer;
use script_bindings::codegen::GenericBindings::PublicKeyCredentialBinding::AuthenticatorAttestationResponseMethods;
use script_bindings::reflector::reflect_dom_object;
use script_bindings::str::DOMString;
use script_bindings::trace::RootedTraceableBox;
use serde_json::json;
use servo_constellation_traits::NewPasskey;

use crate::dom::bindings::codegen::DomTypeHolder::DomTypeHolder;
use crate::dom::bindings::root::DomRoot;
use crate::dom::credentialmanagement::authenticatorresponse::{AuthenticatorResponse, Bytes};
use crate::dom::globalscope::GlobalScope;

/// How the browser can reach the passkey later: it's on this computer.
const TRANSPORT: &str = "internal";

/// <https://www.w3.org/TR/webauthn-3/#iface-authenticatorattestationresponse>
#[dom_struct]
pub(crate) struct AuthenticatorAttestationResponse {
    response: AuthenticatorResponse,
    attestation_object: Bytes,
    authenticator_data: Bytes,
    public_key: Bytes,
    algorithm: i32,
}

impl AuthenticatorAttestationResponse {
    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        client_data: Vec<u8>,
        passkey: NewPasskey,
    ) -> DomRoot<Self> {
        let response = Self {
            response: AuthenticatorResponse::new_inherited(client_data),
            attestation_object: Bytes::new(passkey.attestation_object),
            authenticator_data: Bytes::new(passkey.authenticator_data),
            public_key: Bytes::new(passkey.public_key),
            algorithm: passkey.algorithm,
        };
        reflect_dom_object(cx, Box::new(response), global)
    }

    pub(crate) fn json(&self) -> serde_json::Value {
        json!({
            "clientDataJSON": self.response.client_data().text(),
            "authenticatorData": self.authenticator_data.text(),
            "transports": [TRANSPORT],
            "publicKey": self.public_key.text(),
            "publicKeyAlgorithm": self.algorithm,
            "attestationObject": self.attestation_object.text(),
        })
    }
}

impl AuthenticatorAttestationResponseMethods<DomTypeHolder> for AuthenticatorAttestationResponse {
    /// <https://www.w3.org/TR/webauthn-3/#dom-authenticatorattestationresponse-attestationobject>
    fn AttestationObject(&self, cx: &mut JSContext) -> RootedTraceableBox<HeapArrayBuffer> {
        self.attestation_object.buffer(cx)
    }

    /// <https://www.w3.org/TR/webauthn-3/#dom-authenticatorattestationresponse-gettransports>
    fn GetTransports(&self) -> Vec<DOMString> {
        vec![TRANSPORT.into()]
    }

    /// <https://www.w3.org/TR/webauthn-3/#dom-authenticatorattestationresponse-getauthenticatordata>
    fn GetAuthenticatorData(&self, cx: &mut JSContext) -> RootedTraceableBox<HeapArrayBuffer> {
        self.authenticator_data.buffer(cx)
    }

    /// <https://www.w3.org/TR/webauthn-3/#dom-authenticatorattestationresponse-getpublickey>
    fn GetPublicKey(&self, cx: &mut JSContext) -> Option<RootedTraceableBox<HeapArrayBuffer>> {
        Some(self.public_key.buffer(cx))
    }

    /// <https://www.w3.org/TR/webauthn-3/#dom-authenticatorattestationresponse-getpublickeyalgorithm>
    fn GetPublicKeyAlgorithm(&self) -> i32 {
        self.algorithm
    }
}
