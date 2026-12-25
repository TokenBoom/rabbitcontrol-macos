//! `commands` 模块单元测试（按领域拆分，保持原 64 个测试用例不变）。

use std::net::SocketAddr;
use std::path::Path;

use rc_ui::app_prefs;

use crate::commands::devices_security::{SecurityPrefsSnapshot, UiSecurityPrefsPatch};
use crate::commands::host::{persist_prefs_mutation, start_host_service_with_policy};
use crate::state::{AppState, HostStatusSnapshot};

pub(super) fn save_security_prefs_to_path(
    state: &AppState,
    patch: impl Into<UiSecurityPrefsPatch>,
    path: &Path,
) -> Result<SecurityPrefsSnapshot, String> {
    let patch: UiSecurityPrefsPatch = patch.into();
    let _io = state
        .prefs_io_lock
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let next = {
        let mut prefs = state.prefs.lock().unwrap_or_else(|e| e.into_inner());
        patch.apply_to(&mut prefs)?;
        prefs.clone()
    };
    app_prefs::save_to_path(path, &next)?;
    Ok(SecurityPrefsSnapshot {
        default_encrypt_connection: next.default_encrypt_connection,
        allow_remote_assist: next.allow_remote_assist,
        allow_assist_file_transfer: next.allow_assist_file_transfer,
        show_lan_devices: next.show_lan_devices,
        cert_status: state.cert_status(),
    })
}

pub(super) fn start_host_service_on(
    state: &AppState,
    listen_addr: SocketAddr,
    prefer_hardware: bool,
) -> Result<HostStatusSnapshot, String> {
    start_host_service_with_policy(state, listen_addr, prefer_hardware, true)
}

pub(super) fn persist_allow_remote_assist_to_path(
    state: &AppState,
    enabled: bool,
    path: &Path,
) -> Result<(), String> {
    persist_prefs_mutation(state, path, |prefs| {
        prefs.allow_remote_assist = enabled;
    })
}

pub(super) fn test_loopback_tls() -> (String, String, std::sync::Arc<rustls::ServerConfig>) {
    use std::sync::{Arc, OnceLock};

    use base64::engine::general_purpose::STANDARD as B64;
    use base64::Engine as _;
    use ring::rand::SystemRandom;
    use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_ASN1_SIGNING};
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
    use sha2::{Digest, Sha256};

    static CACHE: OnceLock<(String, String, Arc<rustls::ServerConfig>)> = OnceLock::new();
    CACHE
        .get_or_init(|| {
            const OID_EC_PUB: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x02, 0x01];
            const OID_P256: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x03, 0x01, 0x07];
            const OID_ECDSA_SHA256: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x04, 0x03, 0x02];
            const OID_CN: &[u8] = &[0x55, 0x04, 0x03];

            fn tlv(tag: u8, body: &[u8]) -> Vec<u8> {
                let mut out = Vec::with_capacity(body.len() + 4);
                out.push(tag);
                if body.len() < 128 {
                    out.push(body.len() as u8);
                } else if body.len() <= 0xFF {
                    out.push(0x81);
                    out.push(body.len() as u8);
                } else {
                    out.push(0x82);
                    out.push((body.len() >> 8) as u8);
                    out.push((body.len() & 0xFF) as u8);
                }
                out.extend_from_slice(body);
                out
            }
            let seq = |b: &[u8]| tlv(0x30, b);
            let oid = |o: &[u8]| tlv(0x06, o);
            let bit_str = |b: &[u8]| {
                let mut v = Vec::with_capacity(b.len() + 1);
                v.push(0x00);
                v.extend_from_slice(b);
                tlv(0x03, &v)
            };
            let spki = |pub_bytes: &[u8]| {
                let alg = [oid(OID_EC_PUB), oid(OID_P256)].concat();
                seq(&[seq(&alg), bit_str(pub_bytes)].concat())
            };
            let cn_dn = |cn: &str| {
                let atv = [oid(OID_CN), tlv(0x0C, cn.as_bytes())].concat();
                seq(&tlv(0x31, &seq(&atv)))
            };
            let sign_cert = |ca_kp: &EcdsaKeyPair,
                             serial: u8,
                             issuer: &[u8],
                             subject: &[u8],
                             key: &[u8],
                             exts: &[u8]|
             -> Vec<u8> {
                let sig_alg = seq(&oid(OID_ECDSA_SHA256));
                let validity =
                    seq(&[tlv(0x17, b"250101000000Z"), tlv(0x17, b"350101000000Z")].concat());
                let mut tbs_body = Vec::new();
                tbs_body.extend_from_slice(&tlv(0xA0, &tlv(0x02, &[0x02])));
                tbs_body.extend_from_slice(&tlv(0x02, &[serial]));
                tbs_body.extend_from_slice(&sig_alg);
                tbs_body.extend_from_slice(issuer);
                tbs_body.extend_from_slice(&validity);
                tbs_body.extend_from_slice(subject);
                tbs_body.extend_from_slice(key);
                tbs_body.extend_from_slice(exts);
                let tbs = seq(&tbs_body);
                let sig = ca_kp.sign(&SystemRandom::new(), &tbs).unwrap();
                seq(&[tbs, sig_alg, bit_str(sig.as_ref())].concat())
            };

            let rng = SystemRandom::new();
            let ca_pk8 =
                EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
            let ca_kp =
                EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, ca_pk8.as_ref(), &rng)
                    .unwrap();
            let ca_dn = cn_dn("rc-macos-test-ca");
            let ca_bc = [
                oid(&[0x55, 0x1D, 0x13]),
                tlv(0x01, &[0xFF]),
                tlv(0x04, &seq(&tlv(0x01, &[0xFF]))),
            ]
            .concat();
            let ca_ku = [
                oid(&[0x55, 0x1D, 0x0F]),
                tlv(0x01, &[0xFF]),
                tlv(0x04, &tlv(0x03, &[0x01, 0x86])),
            ]
            .concat();
            let ca_exts = tlv(0xA3, &seq(&[seq(&ca_bc), seq(&ca_ku)].concat()));
            let ca_der = sign_cert(
                &ca_kp,
                1,
                &ca_dn,
                &ca_dn,
                &spki(ca_kp.public_key().as_ref()),
                &ca_exts,
            );

            let srv_pk8 =
                EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
            let srv_kp =
                EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, srv_pk8.as_ref(), &rng)
                    .unwrap();
            let srv_dn = cn_dn("127.0.0.1");
            let srv_bc = [oid(&[0x55, 0x1D, 0x13]), tlv(0x04, &seq(&[]))].concat();
            let srv_ku = [
                oid(&[0x55, 0x1D, 0x0F]),
                tlv(0x01, &[0xFF]),
                tlv(0x04, &tlv(0x03, &[0x05, 0xA0])),
            ]
            .concat();
            let srv_eku = [
                oid(&[0x55, 0x1D, 0x25]),
                tlv(
                    0x04,
                    &seq(&oid(&[0x2B, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01])),
                ),
            ]
            .concat();
            let srv_san = [
                oid(&[0x55, 0x1D, 0x11]),
                tlv(0x04, &seq(&tlv(0x87, &[127, 0, 0, 1]))),
            ]
            .concat();
            let srv_exts = tlv(
                0xA3,
                &seq(&[seq(&srv_bc), seq(&srv_ku), seq(&srv_eku), seq(&srv_san)].concat()),
            );
            let srv_der = sign_cert(
                &ca_kp,
                2,
                &ca_dn,
                &srv_dn,
                &spki(srv_kp.public_key().as_ref()),
                &srv_exts,
            );

            let b64 = B64.encode(&ca_der);
            let mut ca_pem = String::from("-----BEGIN CERTIFICATE-----\n");
            for chunk in b64.as_bytes().chunks(64) {
                ca_pem.push_str(std::str::from_utf8(chunk).unwrap());
                ca_pem.push('\n');
            }
            ca_pem.push_str("-----END CERTIFICATE-----\n");

            let digest = Sha256::digest(&ca_der);
            let mut ca_fp = String::with_capacity(64);
            for b in digest {
                use std::fmt::Write as _;
                let _ = write!(&mut ca_fp, "{b:02x}");
            }

            #[allow(deprecated)]
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let tls_cfg = rustls::ServerConfig::builder_with_provider(provider)
                .with_protocol_versions(&[&rustls::version::TLS13])
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(
                    vec![CertificateDer::from(srv_der)],
                    PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(srv_pk8.as_ref().to_vec())),
                )
                .unwrap();
            (ca_pem, ca_fp, Arc::new(tls_cfg))
        })
        .clone()
}

mod auth_devices_tests;
mod auto_unlock_tests;
mod host_server_tests;
mod power_action_tests;
mod prefs_general_tests;
mod service_network_tests;
mod session_tests;
mod tools_tests;
mod updater_tests;
