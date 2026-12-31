/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */
use std::rc::Rc;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::realm::CurrentRealm;
use script_bindings::codegen::GenericBindings::CredentialsContainerBinding::{
    CredentialCreationOptions, CredentialMediationRequirement, CredentialRequestOptions,
};
use script_bindings::codegen::GenericBindings::PublicKeyCredentialBinding::{
    PublicKeyCredentialCreationOptions, PublicKeyCredentialDescriptor,
};
use script_bindings::codegen::GenericBindings::WindowBinding::WindowMethods;
use script_bindings::codegen::GenericUnionTypes::ArrayBufferViewOrArrayBuffer;
use script_bindings::error::{Error, Fallible};
use script_bindings::reflector::{Reflector, reflect_dom_object};
use script_bindings::str::DOMString;
use servo_base::generic_channel::GenericCallback;
use servo_constellation_traits::{
    PasskeyAnswer, PasskeyRequest, PasskeyWish, ScriptToConstellationMessage,
};
use url::Host;

use crate::dom::abortsignal::{AbortAlgorithm, AbortSignal};
use crate::dom::bindings::buffer_source::get_buffer_source_copy;
use crate::dom::bindings::codegen::Bindings::CredentialsContainerBinding::CredentialsContainerMethods;
use crate::dom::bindings::codegen::DomTypeHolder::DomTypeHolder;
use crate::dom::bindings::refcounted::TrustedPromise;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::DomRoot;
use crate::dom::credentialmanagement::credential::Credential;
use crate::dom::credentialmanagement::publickeycredential::{PUBLIC_KEY, PublicKeyCredential};
use crate::dom::document::{Document, get_registrable_domain_suffix_of_or_is_equal_to};
use crate::dom::globalscope::GlobalScope;
use crate::dom::promise::{Promise, RootedPromise};

#[dom_struct]
pub(crate) struct CredentialsContainer {
    reflector_: Reflector,
}

impl CredentialsContainer {
    pub(crate) fn new_inherited() -> CredentialsContainer {
        CredentialsContainer {
            reflector_: Reflector::new(),
        }
    }

    pub(crate) fn new(cx: &mut JSContext, global: &GlobalScope) -> DomRoot<CredentialsContainer> {
        reflect_dom_object(cx, Box::new(CredentialsContainer::new_inherited()), global)
    }

    /// <https://www.w3.org/TR/credential-management-1/#abstract-opdef-request-a-credential>
    fn request_credential(
        &self,
        cx: &mut CurrentRealm,
        options: &CredentialRequestOptions<DomTypeHolder>,
    ) -> Fallible<RootedPromise> {
        // Step 1. Let settings be the current settings object.
        let global = GlobalScope::from_current_realm(cx);
        // Step 2. Assert: settings is a secure context.
        assert!(global.is_secure_context());
        // Step 3. Let document be settings’s relevant global object's associated Document.
        let document = global.as_window().Document();

        let promise = Promise::new_in_realm(cx);
        // Step 4. If document is not fully active, then return a promise rejected with an "InvalidStateError" DOMException.
        if !document.is_fully_active() {
            promise.reject_error(cx, Error::InvalidState(None));
            return Ok(promise);
        }
        // Step 5. If options.signal is aborted, then return a promise rejected with options.signal’s abort reason.
        if is_aborted(cx, &promise, options.signal.as_deref()) {
            return Ok(promise);
        }
        // There are only passkeys.
        let Some(asked) = &options.publicKey else {
            promise.reject_error(cx, Error::NotSupported(None));
            return Ok(promise);
        };
        let site = asked.rpId.as_ref().map(|site| &*site.0);
        let allowed = ids(&asked.allowCredentials);
        let request = check_mediation(options.mediation)
            .and_then(|()| own_site(&document, site))
            .map(|site| PasskeyRequest {
                challenge: bytes(&asked.challenge),
                site,
                wish: PasskeyWish::Use { allowed },
            });
        match request {
            Ok(request) => ask(cx, &promise, request, options.signal.as_deref(), false),
            Err(error) => promise.reject_error(cx, error),
        }
        Ok(promise)
    }

    /// <https://www.w3.org/TR/credential-management-1/#abstract-opdef-store-a-credential>
    fn store_credential(
        &self,
        cx: &mut CurrentRealm,
        _credential: &Credential,
    ) -> Fallible<RootedPromise> {
        // Step 1. Let settings be the current settings object.
        let global = GlobalScope::from_current_realm(cx);
        // Step 2. Assert: settings is a secure context.
        assert!(global.is_secure_context());

        let promise = Promise::new_in_realm(cx);
        // Step 3. If settings’s relevant global object's associated Document is not fully active, then return a promise rejected with an "InvalidStateError" DOMException.
        if !global.as_window().Document().is_fully_active() {
            promise.reject_error(cx, Error::InvalidState(None));
            return Ok(promise);
        }
        promise.reject_error(cx, Error::NotSupported(None));
        Ok(promise)
    }

    /// <https://www.w3.org/TR/credential-management-1/#abstract-opdef-create-a-credential>
    fn create_credential(
        &self,
        cx: &mut CurrentRealm,
        options: &CredentialCreationOptions<DomTypeHolder>,
    ) -> Fallible<RootedPromise> {
        // Step 1. Let settings be the current settings object.
        let global = GlobalScope::from_current_realm(cx);
        // Step 2. Assert: settings is a secure context.
        assert!(global.is_secure_context());
        // Step 3. Let global be settings’ global object.
        // Step 4. Let document be the relevant global object’s associated Document.
        let document = global.as_window().Document();

        let promise = Promise::new_in_realm(cx);
        // Step 5. If document is not fully active, then return a promise rejected with an "InvalidStateError" DOMException.
        if !document.is_fully_active() {
            promise.reject_error(cx, Error::InvalidState(None));
            return Ok(promise);
        }
        // Step 7. If options.signal is aborted, then return a promise rejected with options.signal’s abort reason.
        if is_aborted(cx, &promise, options.signal.as_deref()) {
            return Ok(promise);
        }
        // There are only passkeys.
        let Some(asked) = &options.publicKey else {
            promise.reject_error(cx, Error::NotSupported(None));
            return Ok(promise);
        };
        let extensions = asked.extensions.as_ref();
        let tells_properties =
            extensions.is_some_and(|extensions| extensions.credProps == Some(true));
        match check_mediation(options.mediation).and_then(|()| new_passkey(&document, asked)) {
            Ok(request) => ask(
                cx,
                &promise,
                request,
                options.signal.as_deref(),
                tells_properties,
            ),
            Err(error) => promise.reject_error(cx, error),
        }
        Ok(promise)
    }
}

/// Rejects the promise if so.
fn is_aborted(cx: &mut JSContext, promise: &RootedPromise, signal: Option<&AbortSignal>) -> bool {
    let Some(signal) = signal.filter(|signal| signal.aborted()) else {
        return false;
    };
    let algorithm = AbortAlgorithm::Credential(Rc::new(promise.to_traced()));
    let mut realm = CurrentRealm::assert(cx);
    let global = GlobalScope::from_current_realm(&mut realm);
    signal.run_abort_algorithm(&mut realm, &global, &algorithm);
    true
}

/// Passkeys can't be offered in a field yet, and nothing goes without asking the person.
fn check_mediation(mediation: CredentialMediationRequirement) -> Fallible<()> {
    match mediation {
        CredentialMediationRequirement::Conditional => Err(Error::Type(
            c"Conditional mediation isn't supported".to_owned(),
        )),
        CredentialMediationRequirement::Silent => Err(Error::NotAllowed(None)),
        _ => Ok(()),
    }
}

/// The website of the passkey, if the page may use it:
/// <https://www.w3.org/TR/webauthn-3/#rp-id>. The vault checks it again.
fn own_site(document: &Document, asked: Option<&str>) -> Fallible<String> {
    let host = match document.origin().effective_domain() {
        Some(host @ Host::Domain(_)) => host,
        _ => return Err(Error::Security(None)),
    };
    let site = match asked {
        None => host,
        Some(site) => get_registrable_domain_suffix_of_or_is_equal_to(site, host)
            .ok_or(Error::Security(None))?,
    };
    Ok(site.to_string())
}

/// <https://www.w3.org/TR/webauthn-3/#sctn-createCredential>
fn new_passkey(
    document: &Document,
    asked: &PublicKeyCredentialCreationOptions,
) -> Fallible<PasskeyRequest> {
    let user_handle = bytes(&asked.user.id);
    if !(1..=64).contains(&user_handle.len()) {
        return Err(Error::Type(
            c"The user's id needs 1 to 64 bytes".to_owned(),
        ));
    }
    let site = asked.rp.id.as_ref().map(DOMString::str);
    let site = own_site(document, site.as_deref())?;
    let algorithms: Vec<i32> = if asked.pubKeyCredParams.is_empty() {
        // ES256 and RS256
        vec![-7, -257]
    } else {
        (asked.pubKeyCredParams.iter())
            .filter(|parameters| *parameters.type_.str() == *PUBLIC_KEY)
            .map(|parameters| parameters.alg)
            .collect()
    };
    if algorithms.is_empty() {
        return Err(Error::NotSupported(None));
    }
    let selection = asked.authenticatorSelection.as_ref();
    let attachment = selection.and_then(|asked| asked.authenticatorAttachment.as_ref());
    let name = |name: &DOMString| PasskeyRequest::new_name(&name.str());
    Ok(PasskeyRequest {
        challenge: bytes(&asked.challenge),
        site,
        wish: PasskeyWish::Create {
            site_name: name(&asked.rp.name),
            user_handle,
            user_name: name(&asked.user.name),
            user_display_name: name(&asked.user.displayName),
            algorithms,
            excluded: ids(&asked.excludeCredentials),
            on_security_key: attachment.is_some_and(|kind| *kind.str() == *"cross-platform"),
        },
    })
}

fn ids(descriptors: &[PublicKeyCredentialDescriptor]) -> Vec<Vec<u8>> {
    (descriptors.iter())
        .filter(|descriptor| *descriptor.type_.str() == *PUBLIC_KEY)
        .map(|descriptor| bytes(&descriptor.id))
        .collect()
}

fn bytes(source: &ArrayBufferViewOrArrayBuffer) -> Vec<u8> {
    get_buffer_source_copy(source.into())
}

/// Asks the browser process. It has the last word on whether this page may ask at all.
fn ask(
    cx: &mut CurrentRealm,
    promise: &RootedPromise,
    request: PasskeyRequest,
    signal: Option<&AbortSignal>,
    tells_properties: bool,
) {
    // The browser process ends pages that send this.
    if !request.fits() {
        return promise.reject_error(cx, Error::NotAllowed(None));
    }
    let global = GlobalScope::from_current_realm(cx);
    let tasks = (global.task_manager())
        .dom_manipulation_task_source()
        .to_sendable();
    let mut trusted = Some(TrustedPromise::from(promise));
    let answer = GenericCallback::new(move |answer| {
        // There is only one answer.
        let Some(promise) = trusted.take() else {
            return;
        };
        let answer = answer.unwrap_or(PasskeyAnswer::Refused);
        tasks.queue(task!(answer_about_passkey: move |cx| {
            let promise = promise.root(cx);
            // The page may have cancelled it meanwhile.
            if promise.is_pending() {
                give_answer(cx, &promise, answer, tells_properties);
            }
        }));
    });
    let Ok(answer) = answer else {
        return promise.reject_error(cx, Error::NotAllowed(None));
    };
    if let Some(signal) = signal {
        signal.add(&AbortAlgorithm::Credential(Rc::new(promise.to_traced())));
    }
    (global.as_window())
        .send_to_constellation(ScriptToConstellationMessage::AskForPasskey(request, answer));
}

fn give_answer(
    cx: &mut JSContext,
    promise: &RootedPromise,
    answer: PasskeyAnswer,
    tells_properties: bool,
) {
    let global = promise.global();
    let credential = match answer {
        PasskeyAnswer::Created {
            client_data,
            passkey,
        } => PublicKeyCredential::created(cx, &global, client_data, passkey, tells_properties),
        PasskeyAnswer::Signed {
            client_data,
            signature,
        } => PublicKeyCredential::used(cx, &global, client_data, signature),
        PasskeyAnswer::AlreadyThere => {
            return promise.reject_error(cx, Error::InvalidState(None));
        },
        PasskeyAnswer::Refused => return promise.reject_error(cx, Error::NotAllowed(None)),
    };
    promise.resolve_native(cx, &credential);
}

impl CredentialsContainerMethods<DomTypeHolder> for CredentialsContainer {
    /// <https://www.w3.org/TR/credential-management-1/#dom-credentialscontainer-get>
    fn Get(
        &self,
        cx: &mut CurrentRealm,
        options: &CredentialRequestOptions<DomTypeHolder>,
    ) -> Fallible<RootedPromise> {
        self.request_credential(cx, options)
    }

    /// <https://www.w3.org/TR/credential-management-1/#dom-credentialscontainer-store>
    fn Store(&self, cx: &mut CurrentRealm, credential: &Credential) -> Fallible<RootedPromise> {
        self.store_credential(cx, credential)
    }

    /// <https://www.w3.org/TR/credential-management-1/#dom-credentialscontainer-create>
    fn Create(
        &self,
        cx: &mut CurrentRealm,
        options: &CredentialCreationOptions<DomTypeHolder>,
    ) -> Fallible<RootedPromise> {
        self.create_credential(cx, options)
    }

    /// Nothing is ever given out silently.
    /// <https://www.w3.org/TR/credential-management-1/#dom-credentialscontainer-preventsilentaccess>
    fn PreventSilentAccess(&self, cx: &mut CurrentRealm) -> Fallible<RootedPromise> {
        let promise = Promise::new_in_realm(cx);
        promise.resolve_native(cx, &());
        Ok(promise)
    }
}
