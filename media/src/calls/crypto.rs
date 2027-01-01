//! The encryption of calls: DTLS 1.3 with X25519MLKEM768, which a quantum computer can't break either,
//! or DTLS 1.2 if the other side knows nothing newer. str0m still has an older version of dimpl, which
//! can't do that, so this goes between them.

use std::sync::{Arc, LazyLock};
use std::time::Instant;

use dimpl::{Dtls, Error, Output};
use str0m::config::{DtlsCert, DtlsVersion, KeyingMaterial};
use str0m::crypto::dtls::{
    DtlsImplError, DtlsInstance, DtlsOutput, DtlsProvider, ProtocolVersion, SrtpProfile,
};
use str0m::crypto::{CryptoError, CryptoProvider, from_feature_flags};

pub static PROVIDER: LazyLock<Arc<CryptoProvider>> = LazyLock::new(|| {
    Arc::new(CryptoProvider {
        dtls_provider: &Provider,
        ..from_feature_flags()
    })
});

#[derive(Debug)]
struct Provider;

impl DtlsProvider for Provider {
    fn generate_certificate(&self) -> Option<DtlsCert> {
        let made = dimpl::certificate::generate_self_signed_certificate().ok()?;
        Some(DtlsCert {
            certificate: made.certificate,
            private_key: made.private_key,
        })
    }

    fn new_dtls(
        &self,
        certificate: &DtlsCert,
        now: Instant,
        _: DtlsVersion,
        mtu: Option<usize>,
    ) -> Result<Box<dyn DtlsInstance>, CryptoError> {
        // The other side has already shown that it's really at its address.
        let mut config = dimpl::Config::builder().use_server_cookie(false);
        if let Some(mtu) = mtu {
            config = config.mtu(mtu);
        }
        let config = (config.build()).map_err(|error| CryptoError::Other(error.to_string()))?;
        let certificate = dimpl::DtlsCertificate {
            certificate: certificate.certificate.clone(),
            private_key: certificate.private_key.clone(),
        };
        let dtls = Dtls::new_auto(Arc::new(config), certificate, now);
        Ok(Box::new(Instance(dtls)))
    }
}

struct Instance(Dtls);

impl std::fmt::Debug for Instance {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Instance")
    }
}

/// str0m only passes them on as texts.
fn old_error(error: Error) -> DtlsImplError {
    log::debug!("The encryption of a call says: {error}");
    match error {
        Error::TransmitQueueFull => DtlsImplError::TransmitQueueFull,
        Error::ConnectionClosed => DtlsImplError::ConnectionClosed,
        Error::RenegotiationAttempt => DtlsImplError::RenegotiationAttempt,
        _ => DtlsImplError::IncompleteServerHello,
    }
}

impl DtlsInstance for Instance {
    fn set_active(&mut self, active: bool) {
        self.0.set_active(active);
    }

    fn handle_packet(&mut self, packet: &[u8]) -> Result<(), DtlsImplError> {
        self.0.handle_packet(packet).map_err(old_error)
    }

    fn poll_output<'a>(&mut self, buf: &'a mut [u8]) -> DtlsOutput<'a> {
        match self.0.poll_output(buf) {
            Output::Packet(packet) => DtlsOutput::Packet(packet),
            Output::BufferTooSmall { needed } => DtlsOutput::BufferTooSmall { needed },
            Output::Timeout(time) => DtlsOutput::Timeout(time),
            Output::Connected => DtlsOutput::Connected,
            Output::PeerCert(certificate) => DtlsOutput::PeerCert(certificate),
            Output::KeyingMaterial(material, profile) => {
                let profile = match profile {
                    dimpl::SrtpProfile::AEAD_AES_256_GCM => SrtpProfile::AEAD_AES_256_GCM,
                    dimpl::SrtpProfile::AEAD_AES_128_GCM => SrtpProfile::AEAD_AES_128_GCM,
                    _ => SrtpProfile::AES128_CM_SHA1_80,
                };
                DtlsOutput::KeyingMaterial(KeyingMaterial::new(&material), profile)
            }
            Output::ApplicationData(data) => DtlsOutput::ApplicationData(data),
            _ => DtlsOutput::CloseNotify,
        }
    }

    fn handle_timeout(&mut self, now: Instant) -> Result<(), DtlsImplError> {
        self.0.handle_timeout(now).map_err(old_error)
    }

    fn send_application_data(&mut self, data: &[u8]) -> Result<usize, DtlsImplError> {
        self.0.send_application_data(data).map_err(old_error)
    }

    fn is_active(&self) -> bool {
        self.0.is_active()
    }

    fn protocol_version(&self) -> Option<ProtocolVersion> {
        let version = self.0.protocol_version()?;
        Some(if version == dimpl::ProtocolVersion::DTLS1_3 {
            ProtocolVersion::DTLS1_3
        } else {
            ProtocolVersion::DTLS1_2
        })
    }

    fn is_closing(&self) -> bool {
        self.0.is_closing()
    }

    fn is_closed(&self) -> bool {
        self.0.is_closed()
    }

    fn close(&mut self) -> Result<(), DtlsImplError> {
        self.0.close().map_err(old_error)
    }
}
