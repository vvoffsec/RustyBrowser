/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use embedder_traits::{self, PermissionFeature, WakeLockType};
use js::context::JSContext;
use js::conversions::ConversionResult;
use js::jsapi::JSObject;
use js::jsval::{ObjectValue, UndefinedValue};
use js::realm::CurrentRealm;
use script_bindings::inheritance::Castable;
use script_bindings::reflector::{Reflector, reflect_dom_object};
use servo_base::generic_channel;
use servo_base::generic_channel::GenericCallback;
use servo_config::pref;
use servo_constellation_traits::{Permission, ScriptToConstellationMessage};

use crate::conversions::Convert;
use crate::dom::RootedPromise;
use crate::dom::bindings::codegen::Bindings::PermissionStatusBinding::{
    PermissionDescriptor, PermissionName, PermissionState, PermissionStatusMethods,
};
use crate::dom::bindings::codegen::Bindings::PermissionsBinding::PermissionsMethods;
use crate::dom::bindings::codegen::Bindings::WindowBinding::Window_Binding::WindowMethods;
use crate::dom::bindings::error::Error;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::DomRoot;
#[cfg(feature = "bluetooth")]
use crate::dom::bluetooth::Bluetooth;
#[cfg(feature = "bluetooth")]
use crate::dom::bluetoothpermissionresult::BluetoothPermissionResult;
use crate::dom::globalscope::GlobalScope;
use crate::dom::permissionstatus::PermissionStatus;
use crate::dom::promise::Promise;
use crate::dom::window::Window;

pub(crate) trait PermissionAlgorithm {
    type Descriptor;
    #[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
    type Status;
    fn create_descriptor(
        cx: &mut JSContext,
        permission_descriptor_obj: js::gc::HandleValue,
    ) -> Result<Self::Descriptor, Error>;
    fn permission_query(
        cx: &mut JSContext,
        promise: &RootedPromise,
        descriptor: &Self::Descriptor,
        status: &Self::Status,
    );
    fn permission_request(
        cx: &mut JSContext,
        promise: &RootedPromise,
        descriptor: &Self::Descriptor,
        status: &Self::Status,
    );
    fn permission_revoke(cx: &mut JSContext, descriptor: &Self::Descriptor, status: &Self::Status);
}

enum Operation {
    Query,
    Request,
    Revoke,
}

// https://w3c.github.io/permissions/#permissions
#[dom_struct]
pub(crate) struct Permissions {
    reflector_: Reflector,
}

impl Permissions {
    pub(crate) fn new_inherited() -> Permissions {
        Permissions {
            reflector_: Reflector::new(),
        }
    }

    pub(crate) fn new(cx: &mut JSContext, global: &GlobalScope) -> DomRoot<Permissions> {
        reflect_dom_object(cx, Box::new(Permissions::new_inherited()), global)
    }

    /// <https://w3c.github.io/permissions/#dom-permissions-query>
    /// <https://w3c.github.io/permissions/#dom-permissions-request>
    /// <https://w3c.github.io/permissions/#dom-permissions-revoke>
    fn manipulate(
        &self,
        cx: &mut CurrentRealm,
        op: Operation,
        permission_desc: *mut JSObject,
        promise: Option<RootedPromise>,
    ) -> RootedPromise {
        rooted!(&in(cx) let mut permission_desc_value = UndefinedValue());
        permission_desc_value
            .handle_mut()
            .set(ObjectValue(permission_desc));

        // (Query, Request) Step 3.
        let p = match promise {
            Some(promise) => promise,
            None => Promise::new_in_realm(cx),
        };

        // (Query, Request, Revoke) Step 1.
        let root_desc = match Permissions::create_descriptor(cx, permission_desc_value.handle()) {
            Ok(descriptor) => descriptor,
            Err(error) => {
                p.reject_error(cx, error);
                return p;
            },
        };

        // (Query, Request) Step 5.
        let status = PermissionStatus::new(cx, &self.global(), &root_desc);

        // (Query, Request, Revoke) Step 2.
        match root_desc.name {
            #[cfg(feature = "bluetooth")]
            PermissionName::Bluetooth => {
                let bluetooth_desc =
                    match Bluetooth::create_descriptor(cx, permission_desc_value.handle()) {
                        Ok(descriptor) => descriptor,
                        Err(error) => {
                            p.reject_error(cx, error);
                            return p;
                        },
                    };

                // (Query, Request) Step 5.
                let result = BluetoothPermissionResult::new(cx, &self.global(), &status);

                match op {
                    // (Request) Step 6 - 8.
                    Operation::Request => {
                        Bluetooth::permission_request(cx, &p, &bluetooth_desc, &result)
                    },

                    // (Query) Step 6 - 7.
                    Operation::Query => {
                        Bluetooth::permission_query(cx, &p, &bluetooth_desc, &result)
                    },

                    Operation::Revoke => {
                        // (Revoke) Step 3.
                        let globalscope = self.global();
                        globalscope
                            .permission_state_invocation_results()
                            .borrow_mut()
                            .remove(&root_desc.name);

                        // (Revoke) Step 4.
                        Bluetooth::permission_revoke(cx, &bluetooth_desc, &result)
                    },
                }
            },
            _ => {
                match op {
                    Operation::Request => {
                        // (Request) Step 6.
                        Permissions::permission_request(cx, &p, &root_desc, &status);

                        // (Request) Step 7. The default algorithm always resolve

                        // (Request) Step 8.
                        p.resolve_native(cx, &status);
                    },
                    Operation::Query => {
                        // (Query) Step 6.
                        Permissions::permission_query(cx, &p, &root_desc, &status);

                        // (Query) Step 7.
                        p.resolve_native(cx, &status);
                    },

                    Operation::Revoke => {
                        // (Revoke) Step 3.
                        let globalscope = self.global();
                        globalscope
                            .permission_state_invocation_results()
                            .borrow_mut()
                            .remove(&root_desc.name);

                        // (Revoke) Step 4.
                        Permissions::permission_revoke(cx, &root_desc, &status);
                    },
                }
            },
        };
        match op {
            // (Revoke) Step 5.
            Operation::Revoke => self.manipulate(cx, Operation::Query, permission_desc, Some(p)),

            // (Query, Request) Step 4.
            _ => p,
        }
    }
}

// Currently these methods use Raw *mut JSObject which is potentially dangerous. We root this object immediately in `self.manipulate`.
impl PermissionsMethods<crate::DomTypeHolder> for Permissions {
    /// <https://w3c.github.io/permissions/#dom-permissions-query>
    fn Query(&self, cx: &mut CurrentRealm, permission_desc: *mut JSObject) -> RootedPromise {
        self.manipulate(cx, Operation::Query, permission_desc, None)
    }

    /// <https://w3c.github.io/permissions/#dom-permissions-request>
    fn Request(&self, cx: &mut CurrentRealm, permission_desc: *mut JSObject) -> RootedPromise {
        self.manipulate(cx, Operation::Request, permission_desc, None)
    }

    /// <https://w3c.github.io/permissions/#dom-permissions-revoke>
    fn Revoke(&self, cx: &mut CurrentRealm, permission_desc: *mut JSObject) -> RootedPromise {
        self.manipulate(cx, Operation::Revoke, permission_desc, None)
    }
}

impl PermissionAlgorithm for Permissions {
    type Descriptor = PermissionDescriptor;
    type Status = PermissionStatus;

    fn create_descriptor(
        cx: &mut JSContext,
        property: js::gc::HandleValue,
    ) -> Result<PermissionDescriptor, Error> {
        match PermissionDescriptor::new(cx, property) {
            Ok(ConversionResult::Success(descriptor)) => Ok(descriptor),
            Ok(ConversionResult::Failure(error)) => Err(Error::Type(error.into_owned())),
            Err(_) => Err(Error::JSFailed),
        }
    }

    /// <https://w3c.github.io/permissions/#dfn-permission-query-algorithm>
    ///
    /// > permission query algorithm:
    /// > Takes an instance of the permission descriptor type and a new or existing instance of
    /// > the permission result type, and updates the permission result type instance with the
    /// > query result. Used by Permissions' query(permission_desc) method and the
    /// > PermissionStatus update steps. If unspecified, this defaults to the default permission
    /// > query algorithm.
    ///
    /// > The default permission query algorithm, given a PermissionDescriptor
    /// > permission_desc and a PermissionStatus status, runs the following steps:
    fn permission_query(
        _cx: &mut JSContext,
        _promise: &RootedPromise,
        _descriptor: &PermissionDescriptor,
        status: &PermissionStatus,
    ) {
        // Step 1. Set status's state to permission_desc's permission state.
        status.set_state(descriptor_permission_state(status.get_query(), None));
    }

    /// <https://w3c.github.io/permissions/#boolean-permission-request-algorithm>
    fn permission_request(
        cx: &mut JSContext,
        promise: &RootedPromise,
        descriptor: &PermissionDescriptor,
        status: &PermissionStatus,
    ) {
        // Each feature asks in its own way.
        Permissions::permission_query(cx, promise, descriptor, status);
    }

    fn permission_revoke(
        _cx: &mut JSContext,
        _descriptor: &PermissionDescriptor,
        _status: &PermissionStatus,
    ) {
    }
}

/// <https://w3c.github.io/permissions/#dfn-permission-state>
pub(crate) fn descriptor_permission_state(
    feature: PermissionName,
    env_settings_obj: Option<&GlobalScope>,
) -> PermissionState {
    // Step 1. If settings wasn't passed, set it to the current settings object.
    let global_scope = match env_settings_obj {
        Some(env_settings_obj) => DomRoot::from_ref(env_settings_obj),
        None => GlobalScope::current().expect("No current global object"),
    };

    // Step 2. If settings is a non-secure context, return "denied".
    if !global_scope.is_secure_context() {
        if pref!(dom_permissions_testing_allowed_in_nonsecure_contexts) {
            return PermissionState::Granted;
        }
        return PermissionState::Denied;
    }

    // Step 3. Let feature be descriptor's name.
    // The caller has already converted the descriptor into a name.

    // Step 4. If there exists a policy-controlled feature for feature and settings'
    // relevant global object has an associated Document run the following step:
    //   1. Let document be settings' relevant global object's associated Document.
    //   2. If document is not allowed to use feature, return "denied".
    if let Some(window) = global_scope.downcast::<Window>() &&
        !window.Document().allowed_to_use_feature(feature)
    {
        return PermissionState::Denied;
    }

    // Step 5 to 8. The browser process knows the website, and what the person has answered. It allows
    // nothing else.
    let Some(permission) = permission_of(feature) else {
        return PermissionState::Denied;
    };
    let Some((sender, answer)) = generic_channel::channel() else {
        return PermissionState::Denied;
    };
    let question = ScriptToConstellationMessage::GetPermission(permission, sender);
    if (global_scope.script_to_constellation_chan())
        .send(question)
        .is_err()
    {
        return PermissionState::Denied;
    }
    state_of(answer.recv().unwrap_or(Some(false)))
}

fn permission_of(feature: PermissionName) -> Option<Permission> {
    match feature {
        PermissionName::Geolocation => Some(Permission::Location),
        PermissionName::Notifications => Some(Permission::Notifications),
        _ => None,
    }
}

fn state_of(answer: Option<bool>) -> PermissionState {
    match answer {
        Some(true) => PermissionState::Granted,
        Some(false) => PermissionState::Denied,
        None => PermissionState::Prompt,
    }
}

/// <https://w3c.github.io/permissions/#request-permission-to-use>
///
/// `answer` runs once, in a task of its own. The state is still "prompt" there if the person hasn't
/// decided.
pub(crate) fn request_permission_to_use(
    name: PermissionName,
    global_scope: &GlobalScope,
    answer: impl FnOnce(&mut JSContext, PermissionState) + Send + 'static,
) {
    let tasks = (global_scope.task_manager())
        .dom_manipulation_task_source()
        .to_sendable();
    let tell = move |state: PermissionState| {
        tasks.queue(task!(answer_about_permission: move |cx| { answer(cx, state) }));
    };
    let state = descriptor_permission_state(name, Some(global_scope));
    let Some(permission) = permission_of(name).filter(|_| state == PermissionState::Prompt) else {
        return tell(state);
    };
    let mut tell = Some(tell);
    let callback = GenericCallback::new(move |answer: Result<Option<bool>, _>| {
        if let Some(tell) = tell.take() {
            tell(state_of(answer.unwrap_or_default()));
        }
    });
    if let Ok(callback) = callback {
        let _ = (global_scope.script_to_constellation_chan()).send(
            ScriptToConstellationMessage::AskForPermission(permission, callback),
        );
    }
}

impl Convert<PermissionFeature> for PermissionName {
    fn convert(self) -> PermissionFeature {
        match self {
            PermissionName::Geolocation => PermissionFeature::Geolocation,
            PermissionName::Notifications => PermissionFeature::Notifications,
            PermissionName::Push => PermissionFeature::Push,
            PermissionName::Midi => PermissionFeature::Midi,
            PermissionName::Camera => PermissionFeature::Camera,
            PermissionName::Microphone => PermissionFeature::Microphone,
            PermissionName::Speaker => PermissionFeature::Speaker,
            PermissionName::Device_info => PermissionFeature::DeviceInfo,
            PermissionName::Background_sync => PermissionFeature::BackgroundSync,
            PermissionName::Bluetooth => PermissionFeature::Bluetooth,
            PermissionName::Persistent_storage => PermissionFeature::PersistentStorage,
            PermissionName::Screen_wake_lock => {
                PermissionFeature::ScreenWakeLock(WakeLockType::Screen)
            },
            PermissionName::Gamepad => PermissionFeature::Gamepad,
        }
    }
}
