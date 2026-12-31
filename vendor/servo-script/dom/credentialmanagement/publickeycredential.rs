/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use base64::Engine as _;
use base64::prelude::BASE64_URL_SAFE_NO_PAD;
use dom_struct::dom_struct;
use js::context::JSContext;
use js::jsapi::JSObject;
use js::jsval::UndefinedValue;
use js::realm::CurrentRealm;
use js::rust::MutableHandle;
use js::rust::wrappers2::JS_ParseJSON;
use js::typedarray::HeapArrayBuffer;
use script_bindings::codegen::GenericBindings::PublicKeyCredentialBinding::{
    AuthenticationExtensionsClientInputs, AuthenticationExtensionsClientOutputs,
    AuthenticatorSelectionCriteria, CredentialPropertiesOutput, PublicKeyCredentialCreationOptions,
    PublicKeyCredentialCreationOptionsJSON, PublicKeyCredentialDescriptor,
    PublicKeyCredentialDescriptorJSON, PublicKeyCredentialMethods, PublicKeyCredentialParameters,
    PublicKeyCredentialRequestOptions, PublicKeyCredentialRequestOptionsJSON,
    PublicKeyCredentialRpEntity, PublicKeyCredentialUserEntity,
};
use script_bindings::codegen::GenericUnionTypes::ArrayBufferViewOrArrayBuffer;
use script_bindings::error::{Error, Fallible};
use script_bindings::inheritance::Castable;
use script_bindings::record::Record;
use script_bindings::reflector::reflect_dom_object;
use script_bindings::str::{DOMString, USVString};
use script_bindings::trace::RootedTraceableBox;
use serde_json::json;
use servo_constellation_traits::{NewPasskey, PasskeySignature};

use crate::dom::bindings::codegen::DomTypeHolder::DomTypeHolder;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::credentialmanagement::authenticatorassertionresponse::AuthenticatorAssertionResponse;
use crate::dom::credentialmanagement::authenticatorattestationresponse::AuthenticatorAttestationResponse;
use crate::dom::credentialmanagement::authenticatorresponse::{AuthenticatorResponse, Bytes};
use crate::dom::credentialmanagement::credential::Credential;
use crate::dom::globalscope::GlobalScope;
use crate::dom::promise::{Promise, RootedPromise};
use crate::dom::window::Window;

/// <https://www.w3.org/TR/webauthn-3/#sctn-automation-model-capabilities>. The keys are on this
/// computer.
const ATTACHMENT: &str = "platform";

/// <https://www.w3.org/TR/webauthn-3/#enum-clientCapability>. These say what the browser can do, and
/// nothing about this person.
const CAPABILITIES: [(&str, bool); 6] = [
    ("conditionalCreate", false),
    ("conditionalGet", false),
    ("hybridTransport", false),
    ("passkeyPlatformAuthenticator", true),
    ("relatedOrigins", false),
    ("userVerifyingPlatformAuthenticator", true),
];

/// A passkey that was made or used. <https://www.w3.org/TR/webauthn-3/#iface-pkcredential>
#[dom_struct]
pub(crate) struct PublicKeyCredential {
    credential: Credential,
    raw_id: Bytes,
    response: Dom<AuthenticatorResponse>,
    /// The page asked whether the browser finds this passkey without its id.
    tells_properties: bool,
}

impl PublicKeyCredential {
    fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        id: Vec<u8>,
        response: &AuthenticatorResponse,
        tells_properties: bool,
    ) -> DomRoot<Self> {
        let raw_id = Bytes::new(id);
        let id = raw_id.text().into();
        let credential = Self {
            credential: Credential::new_inherited(id, DOMString::from_static(PUBLIC_KEY)),
            raw_id,
            response: Dom::from_ref(response),
            tells_properties,
        };
        reflect_dom_object(cx, Box::new(credential), global)
    }

    pub(crate) fn created(
        cx: &mut JSContext,
        global: &GlobalScope,
        client_data: Vec<u8>,
        mut passkey: NewPasskey,
        tells_properties: bool,
    ) -> DomRoot<Self> {
        let id = std::mem::take(&mut passkey.id);
        let response = AuthenticatorAttestationResponse::new(cx, global, client_data, passkey);
        Self::new(cx, global, id, response.upcast(), tells_properties)
    }

    pub(crate) fn used(
        cx: &mut JSContext,
        global: &GlobalScope,
        client_data: Vec<u8>,
        mut signature: PasskeySignature,
    ) -> DomRoot<Self> {
        let id = std::mem::take(&mut signature.id);
        let response = AuthenticatorAssertionResponse::new(cx, global, client_data, signature);
        Self::new(cx, global, id, response.upcast(), false)
    }

    /// <https://www.w3.org/TR/webauthn-3/#dom-publickeycredential-tojson>
    fn json(&self) -> serde_json::Value {
        let response = &*self.response;
        let response = if let Some(new) = response.downcast::<AuthenticatorAttestationResponse>() {
            new.json()
        } else if let Some(used) = response.downcast::<AuthenticatorAssertionResponse>() {
            used.json()
        } else {
            unreachable!("There are only these two");
        };
        let results = if self.tells_properties {
            json!({ "credProps": { "rk": true } })
        } else {
            json!({})
        };
        let id = self.raw_id.text();
        json!({
            "id": id,
            "rawId": id,
            "response": response,
            "authenticatorAttachment": ATTACHMENT,
            "clientExtensionResults": results,
            "type": PUBLIC_KEY,
        })
    }
}

/// The only kind of credential here.
pub(crate) const PUBLIC_KEY: &str = "public-key";

fn decode(cx: &mut JSContext, text: &DOMString) -> Fallible<ArrayBufferViewOrArrayBuffer> {
    let bytes = BASE64_URL_SAFE_NO_PAD
        .decode(&*text.str())
        .map_err(|_| Error::Encoding(Some("This isn't base64url".into())))?;
    let buffer = Bytes::new(bytes).buffer(cx);
    Ok(ArrayBufferViewOrArrayBuffer::ArrayBuffer(buffer))
}

fn decode_all(
    cx: &mut JSContext,
    descriptors: &[PublicKeyCredentialDescriptorJSON],
) -> Fallible<Vec<PublicKeyCredentialDescriptor>> {
    let decoded = descriptors.iter().map(|descriptor| {
        Ok(PublicKeyCredentialDescriptor {
            id: decode(cx, &descriptor.id)?,
            transports: descriptor.transports.clone(),
            type_: descriptor.type_.clone(),
        })
    });
    decoded.collect()
}

fn extensions(
    asked: &Option<AuthenticationExtensionsClientInputs>,
) -> Option<AuthenticationExtensionsClientInputs> {
    asked
        .as_ref()
        .map(|asked| AuthenticationExtensionsClientInputs {
            credProps: asked.credProps,
        })
}

fn selection(asked: &AuthenticatorSelectionCriteria) -> AuthenticatorSelectionCriteria {
    AuthenticatorSelectionCriteria {
        authenticatorAttachment: asked.authenticatorAttachment.clone(),
        requireResidentKey: asked.requireResidentKey,
        residentKey: asked.residentKey.clone(),
        userVerification: asked.userVerification.clone(),
    }
}

impl PublicKeyCredentialMethods<DomTypeHolder> for PublicKeyCredential {
    /// <https://www.w3.org/TR/webauthn-3/#dom-publickeycredential-rawid>
    fn RawId(&self, cx: &mut JSContext) -> RootedTraceableBox<HeapArrayBuffer> {
        self.raw_id.buffer(cx)
    }

    /// <https://www.w3.org/TR/webauthn-3/#dom-publickeycredential-response>
    fn Response(&self) -> DomRoot<AuthenticatorResponse> {
        self.response.as_rooted()
    }

    /// <https://www.w3.org/TR/webauthn-3/#dom-publickeycredential-authenticatorattachment>
    fn GetAuthenticatorAttachment(&self) -> Option<DOMString> {
        Some(ATTACHMENT.into())
    }

    /// <https://www.w3.org/TR/webauthn-3/#dom-publickeycredential-getclientextensionresults>
    fn GetClientExtensionResults(&self) -> AuthenticationExtensionsClientOutputs {
        AuthenticationExtensionsClientOutputs {
            credProps: self
                .tells_properties
                .then_some(CredentialPropertiesOutput { rk: Some(true) }),
        }
    }

    /// Always yes, so that no page learns whether this person has a vault.
    /// <https://www.w3.org/TR/webauthn-3/#dom-publickeycredential-isuserverifyingplatformauthenticatoravailable>
    fn IsUserVerifyingPlatformAuthenticatorAvailable(
        cx: &mut CurrentRealm,
        _global: &Window,
    ) -> RootedPromise {
        let promise = Promise::new_in_realm(cx);
        promise.resolve_native(cx, &true);
        promise
    }

    /// <https://www.w3.org/TR/webauthn-3/#dom-publickeycredential-getclientcapabilities>
    fn GetClientCapabilities(cx: &mut CurrentRealm, _global: &Window) -> RootedPromise {
        let promise = Promise::new_in_realm(cx);
        let mut capabilities = Record::<DOMString, bool>::new();
        for (name, is_there) in CAPABILITIES {
            capabilities.insert(name.into(), is_there);
        }
        promise.resolve_native(cx, &capabilities);
        promise
    }

    /// <https://www.w3.org/TR/webauthn-3/#dom-publickeycredential-parsecreationoptionsfromjson>
    fn ParseCreationOptionsFromJSON(
        cx: &mut JSContext,
        _global: &Window,
        options: &PublicKeyCredentialCreationOptionsJSON,
    ) -> Fallible<RootedTraceableBox<PublicKeyCredentialCreationOptions>> {
        let parameters = options.pubKeyCredParams.iter();
        Ok(RootedTraceableBox::new(PublicKeyCredentialCreationOptions {
            attestation: options.attestation.clone(),
            attestationFormats: options.attestationFormats.clone(),
            authenticatorSelection: options.authenticatorSelection.as_ref().map(selection),
            challenge: decode(cx, &options.challenge)?,
            excludeCredentials: decode_all(cx, &options.excludeCredentials)?,
            extensions: extensions(&options.extensions),
            hints: options.hints.clone(),
            pubKeyCredParams: parameters
                .map(|parameters| PublicKeyCredentialParameters {
                    alg: parameters.alg,
                    type_: parameters.type_.clone(),
                })
                .collect(),
            rp: PublicKeyCredentialRpEntity {
                id: options.rp.id.clone(),
                name: options.rp.name.clone(),
            },
            timeout: options.timeout,
            user: PublicKeyCredentialUserEntity {
                displayName: options.user.displayName.clone(),
                id: decode(cx, &options.user.id)?,
                name: options.user.name.clone(),
            },
        }))
    }

    /// <https://www.w3.org/TR/webauthn-3/#dom-publickeycredential-parserequestoptionsfromjson>
    fn ParseRequestOptionsFromJSON(
        cx: &mut JSContext,
        _global: &Window,
        options: &PublicKeyCredentialRequestOptionsJSON,
    ) -> Fallible<RootedTraceableBox<PublicKeyCredentialRequestOptions>> {
        let site = options.rpId.as_ref();
        Ok(RootedTraceableBox::new(PublicKeyCredentialRequestOptions {
            allowCredentials: decode_all(cx, &options.allowCredentials)?,
            challenge: decode(cx, &options.challenge)?,
            extensions: extensions(&options.extensions),
            hints: options.hints.clone(),
            rpId: site.map(|site| USVString::from(site.str().to_string())),
            timeout: options.timeout,
            userVerification: options.userVerification.clone(),
        }))
    }

    /// <https://www.w3.org/TR/webauthn-3/#dom-publickeycredential-tojson>
    #[expect(unsafe_code)]
    fn ToJSON(&self, cx: &mut JSContext, mut rval: MutableHandle<*mut JSObject>) -> Fallible<()> {
        let text: Vec<u16> = self.json().to_string().encode_utf16().collect();
        rooted!(&in(cx) let mut value = UndefinedValue());
        let is_parsed =
            unsafe { JS_ParseJSON(cx, text.as_ptr(), text.len() as u32, value.handle_mut()) };
        if !is_parsed {
            return Err(Error::JSFailed);
        }
        rval.set(value.to_object());
        Ok(())
    }
}
