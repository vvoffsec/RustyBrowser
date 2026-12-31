/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// https://www.w3.org/TR/webauthn-3/#iface-pkcredential
[Pref="dom_credential_management_enabled", Exposed=Window, SecureContext]
interface PublicKeyCredential : Credential {
  readonly attribute ArrayBuffer rawId;
  readonly attribute AuthenticatorResponse response;
  readonly attribute DOMString? authenticatorAttachment;
  AuthenticationExtensionsClientOutputs getClientExtensionResults();
  static Promise<boolean> isUserVerifyingPlatformAuthenticatorAvailable();
  static Promise<record<DOMString, boolean>> getClientCapabilities();
  [Throws] static PublicKeyCredentialCreationOptions parseCreationOptionsFromJSON(PublicKeyCredentialCreationOptionsJSON options);
  [Throws] static PublicKeyCredentialRequestOptions parseRequestOptionsFromJSON(PublicKeyCredentialRequestOptionsJSON options);
  [Throws] object toJSON();
};

// https://www.w3.org/TR/webauthn-3/#iface-authenticatorresponse
[Pref="dom_credential_management_enabled", Exposed=Window, SecureContext]
interface AuthenticatorResponse {
  readonly attribute ArrayBuffer clientDataJSON;
};

// https://www.w3.org/TR/webauthn-3/#iface-authenticatorattestationresponse
[Pref="dom_credential_management_enabled", Exposed=Window, SecureContext]
interface AuthenticatorAttestationResponse : AuthenticatorResponse {
  readonly attribute ArrayBuffer attestationObject;
  sequence<DOMString> getTransports();
  ArrayBuffer getAuthenticatorData();
  ArrayBuffer? getPublicKey();
  long getPublicKeyAlgorithm();
};

// https://www.w3.org/TR/webauthn-3/#iface-authenticatorassertionresponse
[Pref="dom_credential_management_enabled", Exposed=Window, SecureContext]
interface AuthenticatorAssertionResponse : AuthenticatorResponse {
  readonly attribute ArrayBuffer authenticatorData;
  readonly attribute ArrayBuffer signature;
  readonly attribute ArrayBuffer? userHandle;
};

// https://www.w3.org/TR/webauthn-3/#dictdef-publickeycredentialcreationoptions
dictionary PublicKeyCredentialCreationOptions {
  required PublicKeyCredentialRpEntity rp;
  required PublicKeyCredentialUserEntity user;
  required BufferSource challenge;
  required sequence<PublicKeyCredentialParameters> pubKeyCredParams;
  unsigned long timeout;
  sequence<PublicKeyCredentialDescriptor> excludeCredentials = [];
  AuthenticatorSelectionCriteria authenticatorSelection;
  sequence<DOMString> hints = [];
  DOMString attestation = "none";
  sequence<DOMString> attestationFormats = [];
  AuthenticationExtensionsClientInputs extensions;
};

// https://www.w3.org/TR/webauthn-3/#dictdef-publickeycredentialrequestoptions
dictionary PublicKeyCredentialRequestOptions {
  required BufferSource challenge;
  unsigned long timeout;
  USVString rpId;
  sequence<PublicKeyCredentialDescriptor> allowCredentials = [];
  DOMString userVerification = "preferred";
  sequence<DOMString> hints = [];
  AuthenticationExtensionsClientInputs extensions;
};

dictionary PublicKeyCredentialRpEntity {
  required DOMString name;
  DOMString id;
};

dictionary PublicKeyCredentialUserEntity {
  required DOMString name;
  required BufferSource id;
  required DOMString displayName;
};

dictionary PublicKeyCredentialParameters {
  required DOMString type;
  required long alg;
};

dictionary PublicKeyCredentialDescriptor {
  required DOMString type;
  required BufferSource id;
  sequence<DOMString> transports;
};

dictionary AuthenticatorSelectionCriteria {
  DOMString authenticatorAttachment;
  DOMString residentKey;
  boolean requireResidentKey = false;
  DOMString userVerification = "preferred";
};

// https://www.w3.org/TR/webauthn-3/#dictdef-authenticationextensionsclientinputs
dictionary AuthenticationExtensionsClientInputs {
  boolean credProps;
};

// https://www.w3.org/TR/webauthn-3/#dictdef-authenticationextensionsclientoutputs
dictionary AuthenticationExtensionsClientOutputs {
  CredentialPropertiesOutput credProps;
};

dictionary CredentialPropertiesOutput {
  boolean rk;
};

// https://www.w3.org/TR/webauthn-3/#dictdef-publickeycredentialcreationoptionsjson
dictionary PublicKeyCredentialCreationOptionsJSON {
  required PublicKeyCredentialRpEntity rp;
  required PublicKeyCredentialUserEntityJSON user;
  required DOMString challenge;
  required sequence<PublicKeyCredentialParameters> pubKeyCredParams;
  unsigned long timeout;
  sequence<PublicKeyCredentialDescriptorJSON> excludeCredentials = [];
  AuthenticatorSelectionCriteria authenticatorSelection;
  sequence<DOMString> hints = [];
  DOMString attestation = "none";
  sequence<DOMString> attestationFormats = [];
  AuthenticationExtensionsClientInputs extensions;
};

// https://www.w3.org/TR/webauthn-3/#dictdef-publickeycredentialrequestoptionsjson
dictionary PublicKeyCredentialRequestOptionsJSON {
  required DOMString challenge;
  unsigned long timeout;
  DOMString rpId;
  sequence<PublicKeyCredentialDescriptorJSON> allowCredentials = [];
  DOMString userVerification = "preferred";
  sequence<DOMString> hints = [];
  AuthenticationExtensionsClientInputs extensions;
};

dictionary PublicKeyCredentialUserEntityJSON {
  required DOMString id;
  required DOMString name;
  required DOMString displayName;
};

dictionary PublicKeyCredentialDescriptorJSON {
  required DOMString type;
  required DOMString id;
  sequence<DOMString> transports;
};
