//! RFC 5280 X.509 CA and leaf certificate minting backed by `ring`, with
//! upgrade compatibility for existing RSA-2048 CA keys written by older releases.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use ring::digest::{SHA1_FOR_LEGACY_USE_ONLY, digest};
use ring::rand::{SecureRandom, SystemRandom};
use ring::rsa;
use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair, RSA_PKCS1_SHA256};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};

use crate::error::NetError;

/// The CA's fixed subject common name across regenerations.
pub const CA_SUBJECT_COMMON_NAME: &str = "agent-shim front door CA";
/// CA validity in days (~10 years).
pub const CA_VALIDITY_DAYS: i64 = 3650;
/// Leaf validity in days (397 days).
pub const LEAF_VALIDITY_DAYS: i64 = 397;
/// Names bound into the front door's provider listener leaf certificate.
pub const LOOPBACK_LEAF_NAMES: &[&str] = &["127.0.0.1", "localhost"];

const SECONDS_PER_DAY: i64 = 86_400;
const SERIAL_NUMBER_BYTES: usize = 16;

const TAG_BOOLEAN: u8 = 0x01;
const TAG_INTEGER: u8 = 0x02;
const TAG_BIT_STRING: u8 = 0x03;
const TAG_OCTET_STRING: u8 = 0x04;
const TAG_NULL: u8 = 0x05;
const TAG_OID: u8 = 0x06;
const TAG_UTF8_STRING: u8 = 0x0c;
const TAG_UTC_TIME: u8 = 0x17;
const TAG_GENERALIZED_TIME: u8 = 0x18;
const TAG_SEQUENCE: u8 = 0x30;
const TAG_SET: u8 = 0x31;
const TAG_VERSION: u8 = 0xa0;
const TAG_EXTENSIONS: u8 = 0xa3;
const TAG_GENERAL_NAME_DNS: u8 = 0x82;
const TAG_GENERAL_NAME_IP: u8 = 0x87;
const TAG_KEY_IDENTIFIER: u8 = 0x80;

const OID_COMMON_NAME: &str = "2.5.4.3";
const OID_SHA256_WITH_RSA: &str = "1.2.840.113549.1.1.11";
const OID_EC_PUBLIC_KEY: &str = "1.2.840.10045.2.1";
const OID_SECP256R1: &str = "1.2.840.10045.3.1.7";
const OID_ECDSA_WITH_SHA256: &str = "1.2.840.10045.4.3.2";
const OID_SUBJECT_KEY_IDENTIFIER: &str = "2.5.29.14";
const OID_KEY_USAGE: &str = "2.5.29.15";
const OID_SUBJECT_ALT_NAME: &str = "2.5.29.17";
const OID_BASIC_CONSTRAINTS: &str = "2.5.29.19";
const OID_AUTHORITY_KEY_IDENTIFIER: &str = "2.5.29.35";
const OID_EXT_KEY_USAGE: &str = "2.5.29.37";
const OID_SERVER_AUTH: &str = "1.3.6.1.5.5.7.3.1";

const VERSION_3: u8 = 2;
const KEY_USAGE_DIGITAL_SIGNATURE: u8 = 0;
const KEY_USAGE_KEY_CERT_SIGN: u8 = 5;
const KEY_USAGE_CRL_SIGN: u8 = 6;

const PEM_BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// A CA certificate and private key in PEM format.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaMaterial {
    pub cert_pem: String,
    pub key_pem: String,
}

/// A leaf certificate and private key in PEM format.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeafCert {
    pub cert_pem: String,
    pub key_pem: String,
}

/// Persistence interface for the front door CA.
pub trait CaStore {
    /// Loads both `ca.pem` and `ca.key`, returning `Ok(None)` when either is absent.
    ///
    /// # Errors
    ///
    /// Returns any filesystem I/O error other than `NotFound`.
    fn load_ca(&self) -> io::Result<Option<CaMaterial>>;

    /// Persists both `ca.pem` and `ca.key` (`ca.key` restricted to mode `0600` on Unix).
    ///
    /// # Errors
    ///
    /// Returns any filesystem I/O or permission error.
    fn write_ca(&self, ca: &CaMaterial) -> io::Result<()>;
}

/// Real filesystem implementation of [`CaStore`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FsCaStore {
    pub ca_dir: PathBuf,
    pub ca_cert_file: PathBuf,
    pub ca_key_file: PathBuf,
}

impl CaStore for FsCaStore {
    fn load_ca(&self) -> io::Result<Option<CaMaterial>> {
        let cert_pem = match fs::read_to_string(&self.ca_cert_file) {
            Ok(s) => s,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        let key_pem = match fs::read_to_string(&self.ca_key_file) {
            Ok(s) => s,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        Ok(Some(CaMaterial { cert_pem, key_pem }))
    }

    fn write_ca(&self, ca: &CaMaterial) -> io::Result<()> {
        fs::create_dir_all(&self.ca_dir)?;
        fs::write(&self.ca_cert_file, ca.cert_pem.as_bytes())?;
        fs::write(&self.ca_key_file, ca.key_pem.as_bytes())?;
        #[cfg(unix)]
        agent_shim_os::fs::chmod_0600(&self.ca_key_file)?;
        Ok(())
    }
}

/// Thread-safe cache of minted leaf certificates under one CA.
pub struct LeafCache {
    ca: CaMaterial,
    now_secs: Box<dyn Fn() -> i64 + Send + Sync>,
    entries: Mutex<BTreeMap<String, LeafCert>>,
}

impl std::fmt::Debug for LeafCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LeafCache").finish_non_exhaustive()
    }
}

impl LeafCache {
    /// Creates a [`LeafCache`] using the host system clock.
    #[must_use]
    pub fn new(ca: CaMaterial) -> Self {
        Self::with_clock(ca, now_unix_secs)
    }

    /// Creates a [`LeafCache`] with a custom Unix-seconds clock source.
    #[must_use]
    pub fn with_clock<F>(ca: CaMaterial, now_secs: F) -> Self
    where
        F: Fn() -> i64 + Send + Sync + 'static,
    {
        Self {
            ca,
            now_secs: Box::new(now_secs),
            entries: Mutex::new(BTreeMap::new()),
        }
    }

    /// Returns a cached leaf for `host` or mints and caches a single-SAN leaf for it.
    ///
    /// # Errors
    ///
    /// Returns [`NetError`] if CA parsing or leaf signing fails.
    pub fn get_or_mint(&self, host: &str) -> Result<LeafCert, NetError> {
        self.get_or_mint_names(host, &[host])
    }

    /// Returns a cached leaf under `cache_key` or mints and caches a leaf covering `names`.
    ///
    /// # Errors
    ///
    /// Returns [`NetError`] if `names` is empty or signing fails.
    pub fn get_or_mint_names(&self, cache_key: &str, names: &[&str]) -> Result<LeafCert, NetError> {
        if let Some(existing) = self
            .entries
            .lock()
            .map_err(|_| NetError::X509("leaf cache lock poisoned".to_owned()))?
            .get(cache_key)
            .cloned()
        {
            return Ok(existing);
        }
        let minted = mint_leaf(&self.ca, names, (self.now_secs)())?;
        let mut guard = self
            .entries
            .lock()
            .map_err(|_| NetError::X509("leaf cache lock poisoned".to_owned()))?;
        let stored = guard.entry(cache_key.to_owned()).or_insert(minted);
        Ok(stored.clone())
    }
}

/// Returns current wall-clock time as Unix seconds.
#[must_use]
pub fn now_unix_secs() -> i64 {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(dur.as_secs()).unwrap_or(i64::MAX)
}

/// Encodes an IPv4 (4 bytes) or IPv6 (16 bytes) literal for an X.509 `iPAddress` SAN.
///
/// # Errors
///
/// Returns [`NetError::InvalidInput`] if `address` is neither a valid IPv4 nor IPv6 address.
pub fn ip_bytes(address: &str) -> Result<Vec<u8>, NetError> {
    if let Ok(v4) = address.parse::<Ipv4Addr>() {
        return Ok(v4.octets().to_vec());
    }
    if let Ok(v6) = address.parse::<Ipv6Addr>() {
        return Ok(v6.octets().to_vec());
    }
    Err(NetError::InvalidInput(format!(
        "{address} is not an IP address"
    )))
}

fn tlv(tag: u8, content: &[u8]) -> Vec<u8> {
    let len = content.len();
    let mut out = Vec::with_capacity(len + 6);
    out.push(tag);
    if len <= 0x7f {
        #[allow(clippy::cast_possible_truncation)]
        out.push(len as u8);
    } else {
        let mut len_bytes = [0u8; std::mem::size_of::<usize>()];
        let mut count = 0usize;
        let mut remaining = len;
        while remaining > 0 {
            #[allow(clippy::cast_possible_truncation)]
            {
                len_bytes[len_bytes.len() - 1 - count] = (remaining & 0xff) as u8;
            }
            count += 1;
            remaining >>= 8;
        }
        #[allow(clippy::cast_possible_truncation)]
        out.push(0x80 | (count as u8));
        out.extend_from_slice(&len_bytes[len_bytes.len() - count..]);
    }
    out.extend_from_slice(content);
    out
}

fn sequence(parts: &[&[u8]]) -> Vec<u8> {
    let total: usize = parts.iter().map(|p| p.len()).sum();
    let mut content = Vec::with_capacity(total);
    for p in parts {
        content.extend_from_slice(p);
    }
    tlv(TAG_SEQUENCE, &content)
}

fn unsigned_integer(magnitude: &[u8]) -> Vec<u8> {
    let mut start = 0usize;
    while start + 1 < magnitude.len() && magnitude[start] == 0 {
        start += 1;
    }
    let trimmed = &magnitude[start..];
    if trimmed.first().is_some_and(|b| (b & 0x80) != 0) {
        let mut padded = Vec::with_capacity(trimmed.len() + 1);
        padded.push(0);
        padded.extend_from_slice(trimmed);
        tlv(TAG_INTEGER, &padded)
    } else {
        tlv(TAG_INTEGER, trimmed)
    }
}

fn small_integer(value: u8) -> Vec<u8> {
    unsigned_integer(&[value])
}

fn encode_oid(dotted: &str) -> Result<Vec<u8>, NetError> {
    let arcs: Vec<u64> = dotted
        .split('.')
        .map(|part| {
            part.parse::<u64>()
                .map_err(|_| NetError::X509(format!("invalid object identifier {dotted}")))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let (first, second, rest) = match arcs.as_slice() {
        [first, second, rest @ ..] => (*first, *second, rest),
        _ => {
            return Err(NetError::X509(format!(
                "invalid object identifier {dotted}"
            )));
        }
    };
    let mut encoded = Vec::new();
    for arc in std::iter::once(first * 40 + second).chain(rest.iter().copied()) {
        let mut groups = vec![(arc & 0x7f) as u8];
        let mut rem = arc >> 7;
        while rem > 0 {
            groups.push(((rem & 0x7f) as u8) | 0x80);
            rem >>= 7;
        }
        groups.reverse();
        encoded.extend_from_slice(&groups);
    }
    Ok(tlv(TAG_OID, &encoded))
}

fn boolean_der(value: bool) -> Vec<u8> {
    tlv(TAG_BOOLEAN, &[if value { 0xff } else { 0x00 }])
}

fn octet_string(content: &[u8]) -> Vec<u8> {
    tlv(TAG_OCTET_STRING, content)
}

fn whole_bit_string(content: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(content.len() + 1);
    body.push(0);
    body.extend_from_slice(content);
    tlv(TAG_BIT_STRING, &body)
}

fn unix_secs_to_utc(unix_secs: i64) -> (i64, u32, u32, u32, u32, u32) {
    let days = unix_secs.div_euclid(SECONDS_PER_DAY);
    let rem = u32::try_from(unix_secs.rem_euclid(SECONDS_PER_DAY)).unwrap_or(0);
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;

    // Howard Hinnant's civil-from-days algorithm over the proleptic Gregorian calendar.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097).cast_unsigned();
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe.cast_signed() + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    #[allow(clippy::cast_possible_truncation)]
    (year, m as u32, d as u32, hour, minute, second)
}

fn encode_time(unix_secs: i64) -> Result<Vec<u8>, NetError> {
    let (year, month, day, hour, minute, second) = unix_secs_to_utc(unix_secs);
    if !(0..=9999).contains(&year) {
        return Err(NetError::X509(format!("year {year} out of X.509 range")));
    }
    if (1950..=2049).contains(&year) {
        let two_digit = year.rem_euclid(100);
        let text = format!("{two_digit:02}{month:02}{day:02}{hour:02}{minute:02}{second:02}Z");
        Ok(tlv(TAG_UTC_TIME, text.as_bytes()))
    } else {
        let text = format!("{year:04}{month:02}{day:02}{hour:02}{minute:02}{second:02}Z");
        Ok(tlv(TAG_GENERALIZED_TIME, text.as_bytes()))
    }
}

fn common_name_only(common_name: &str) -> Result<Vec<u8>, NetError> {
    let attr = sequence(&[
        &encode_oid(OID_COMMON_NAME)?,
        &tlv(TAG_UTF8_STRING, common_name.as_bytes()),
    ]);
    let set = tlv(TAG_SET, &attr);
    Ok(sequence(&[&set]))
}

fn extension(extension_oid: &str, critical: bool, value: &[u8]) -> Result<Vec<u8>, NetError> {
    let oid_bytes = encode_oid(extension_oid)?;
    let value_bytes = octet_string(value);
    let crit = boolean_der(true);
    if critical {
        Ok(sequence(&[&oid_bytes, &crit, &value_bytes]))
    } else {
        Ok(sequence(&[&oid_bytes, &value_bytes]))
    }
}

fn key_usage_extension(bits: &[u8]) -> Result<Vec<u8>, NetError> {
    let highest = bits.iter().copied().max().unwrap_or(0);
    let byte_count = usize::from(highest / 8) + 1;
    let mut bytes = vec![0u8; byte_count];
    for &bit in bits {
        let index = usize::from(bit / 8);
        bytes[index] |= 0x80u8 >> (bit % 8);
    }
    let unused_bits = 7 - (highest % 8);
    let mut payload = Vec::with_capacity(bytes.len() + 1);
    payload.push(unused_bits);
    payload.extend_from_slice(&bytes);
    extension(OID_KEY_USAGE, true, &tlv(TAG_BIT_STRING, &payload))
}

fn basic_constraints_extension(is_ca: bool) -> Result<Vec<u8>, NetError> {
    let inner = if is_ca {
        let b = boolean_der(true);
        sequence(&[&b])
    } else {
        sequence(&[])
    };
    extension(OID_BASIC_CONSTRAINTS, true, &inner)
}

fn subject_key_identifier_extension(spki_key_bytes: &[u8]) -> Result<Vec<u8>, NetError> {
    let sha1 = digest(&SHA1_FOR_LEGACY_USE_ONLY, spki_key_bytes);
    extension(
        OID_SUBJECT_KEY_IDENTIFIER,
        false,
        &octet_string(sha1.as_ref()),
    )
}

fn ec_p256_spki(public_key_bytes: &[u8]) -> Result<Vec<u8>, NetError> {
    let ec_oid = encode_oid(OID_EC_PUBLIC_KEY)?;
    let curve_oid = encode_oid(OID_SECP256R1)?;
    let alg = sequence(&[&ec_oid, &curve_oid]);
    let bits = whole_bit_string(public_key_bytes);
    Ok(sequence(&[&alg, &bits]))
}

fn ecdsa_sha256_alg_id() -> Result<Vec<u8>, NetError> {
    let sig_oid = encode_oid(OID_ECDSA_WITH_SHA256)?;
    Ok(sequence(&[&sig_oid]))
}

fn rsa_sha256_alg_id() -> Result<Vec<u8>, NetError> {
    let sig_oid = encode_oid(OID_SHA256_WITH_RSA)?;
    let null = tlv(TAG_NULL, &[]);
    Ok(sequence(&[&sig_oid, &null]))
}

fn encode_base64_standard(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(char::from(PEM_BASE64[((triple >> 18) & 0x3f) as usize]));
        out.push(char::from(PEM_BASE64[((triple >> 12) & 0x3f) as usize]));
        if chunk.len() > 1 {
            out.push(char::from(PEM_BASE64[((triple >> 6) & 0x3f) as usize]));
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(char::from(PEM_BASE64[(triple & 0x3f) as usize]));
        } else {
            out.push('=');
        }
    }
    out
}

fn to_pem(label: &str, der: &[u8]) -> String {
    let b64 = encode_base64_standard(der);
    let mut out = format!("-----BEGIN {label}-----\n");
    for chunk in b64.as_bytes().chunks(64) {
        if let Ok(line) = std::str::from_utf8(chunk) {
            out.push_str(line);
            out.push('\n');
        }
    }
    out.push_str(&format!("-----END {label}-----\n"));
    out
}

#[derive(Clone, Copy)]
struct DerElement {
    tag: u8,
    start: usize,
    content_start: usize,
    end: usize,
}

fn read_element(buf: &[u8], offset: usize) -> Result<DerElement, NetError> {
    let tag = *buf
        .get(offset)
        .ok_or_else(|| NetError::X509("truncated DER".to_owned()))?;
    let first = *buf
        .get(offset + 1)
        .ok_or_else(|| NetError::X509("truncated DER".to_owned()))?;
    let (length, content_start) = if (first & 0x80) == 0 {
        (usize::from(first), offset + 2)
    } else {
        let count = usize::from(first & 0x7f);
        if count == 0 || count > std::mem::size_of::<usize>() {
            return Err(NetError::X509("unsupported DER length".to_owned()));
        }
        if offset + 2 + count > buf.len() {
            return Err(NetError::X509("truncated DER".to_owned()));
        }
        let mut length = 0usize;
        for idx in 0..count {
            length = (length << 8) | usize::from(buf[offset + 2 + idx]);
        }
        (length, offset + 2 + count)
    };
    let end = content_start
        .checked_add(length)
        .ok_or_else(|| NetError::X509("truncated DER".to_owned()))?;
    if end > buf.len() {
        return Err(NetError::X509("truncated DER".to_owned()));
    }
    Ok(DerElement {
        tag,
        start: offset,
        content_start,
        end,
    })
}

fn subject_name_and_spki_key_bytes(cert_der: &[u8]) -> Result<(Vec<u8>, Vec<u8>), NetError> {
    let cert = read_element(cert_der, 0)?;
    if cert.tag != TAG_SEQUENCE {
        return Err(NetError::X509(
            "certificate is not a DER SEQUENCE".to_owned(),
        ));
    }
    let tbs = read_element(cert_der, cert.content_start)?;
    if tbs.tag != TAG_SEQUENCE || tbs.end > cert.end {
        return Err(NetError::X509("missing TBSCertificate SEQUENCE".to_owned()));
    }
    let mut cursor = read_element(cert_der, tbs.content_start)?;
    if cursor.tag == TAG_VERSION {
        cursor = read_element(cert_der, cursor.end)?;
    }
    // After serialNumber: signature, issuer, validity (3 hops to subject).
    for _ in 0..3 {
        cursor = read_element(cert_der, cursor.end)?;
    }
    let subject = read_element(cert_der, cursor.end)?;
    if subject.end > tbs.end {
        return Err(NetError::X509("certificate has no subject".to_owned()));
    }
    let spki = read_element(cert_der, subject.end)?;
    if spki.tag != TAG_SEQUENCE || spki.end > tbs.end {
        return Err(NetError::X509(
            "certificate has no subjectPublicKeyInfo".to_owned(),
        ));
    }
    let spki_alg = read_element(cert_der, spki.content_start)?;
    let spki_bits = read_element(cert_der, spki_alg.end)?;
    if spki_bits.tag != TAG_BIT_STRING || spki_bits.content_start >= spki_bits.end {
        return Err(NetError::X509(
            "subjectPublicKey is not a valid BIT STRING".to_owned(),
        ));
    }
    if cert_der[spki_bits.content_start] != 0 {
        return Err(NetError::X509(
            "subjectPublicKey BIT STRING has non-zero unused bits".to_owned(),
        ));
    }
    Ok((
        cert_der[subject.start..subject.end].to_vec(),
        cert_der[spki_bits.content_start + 1..spki_bits.end].to_vec(),
    ))
}

fn random_serial(rng: &SystemRandom) -> Result<Vec<u8>, NetError> {
    let mut bytes = vec![0u8; SERIAL_NUMBER_BYTES];
    rng.fill(&mut bytes)
        .map_err(|_| NetError::X509("random number generation failed".to_owned()))?;
    bytes[0] = (bytes[0] & 0x7f) | 0x40;
    Ok(bytes)
}

enum CaSigningKey {
    EcdsaP256(EcdsaKeyPair),
    Rsa(rsa::KeyPair),
}

impl CaSigningKey {
    fn from_pem(key_pem: &str) -> Result<Self, NetError> {
        let parsed = PrivateKeyDer::from_pem_slice(key_pem.as_bytes())
            .map_err(|err| NetError::X509(format!("invalid CA private key PEM: {err}")))?;
        let rng = SystemRandom::new();
        match parsed {
            PrivateKeyDer::Pkcs8(pkcs8) => {
                if let Ok(ec) = EcdsaKeyPair::from_pkcs8(
                    &ECDSA_P256_SHA256_ASN1_SIGNING,
                    pkcs8.secret_pkcs8_der(),
                    &rng,
                ) {
                    return Ok(Self::EcdsaP256(ec));
                }
                if let Ok(rsa_key) = rsa::KeyPair::from_pkcs8(pkcs8.secret_pkcs8_der()) {
                    return Ok(Self::Rsa(rsa_key));
                }
                Err(NetError::X509(
                    "unsupported PKCS#8 CA key (expected ECDSA P-256 or RSA)".to_owned(),
                ))
            }
            PrivateKeyDer::Pkcs1(pkcs1) => {
                let rsa_key = rsa::KeyPair::from_der(pkcs1.secret_pkcs1_der())
                    .map_err(|err| NetError::X509(format!("invalid PKCS#1 RSA CA key: {err}")))?;
                Ok(Self::Rsa(rsa_key))
            }
            _ => Err(NetError::X509(
                "unsupported CA private key format (expected PKCS#8 or PKCS#1)".to_owned(),
            )),
        }
    }

    fn algorithm_id(&self) -> Result<Vec<u8>, NetError> {
        match self {
            Self::EcdsaP256(_) => ecdsa_sha256_alg_id(),
            Self::Rsa(_) => rsa_sha256_alg_id(),
        }
    }

    fn sign(&self, tbs: &[u8], rng: &SystemRandom) -> Result<Vec<u8>, NetError> {
        match self {
            Self::EcdsaP256(ec) => {
                let sig = ec
                    .sign(rng, tbs)
                    .map_err(|_| NetError::X509("ECDSA signing failed".to_owned()))?;
                Ok(sig.as_ref().to_vec())
            }
            Self::Rsa(rsa_key) => {
                let mut sig = vec![0u8; rsa_key.public().modulus_len()];
                rsa_key
                    .sign(&RSA_PKCS1_SHA256, rng, tbs, &mut sig)
                    .map_err(|_| NetError::X509("RSA signing failed".to_owned()))?;
                Ok(sig)
            }
        }
    }
}

fn assemble_certificate(
    subject_spki: &[u8],
    subject_name: &[u8],
    issuer_name: &[u8],
    signing_key: &CaSigningKey,
    not_before_secs: i64,
    not_after_secs: i64,
    extensions: &[Vec<u8>],
) -> Result<Vec<u8>, NetError> {
    let rng = SystemRandom::new();
    let version = tlv(TAG_VERSION, &small_integer(VERSION_3));
    let serial = unsigned_integer(&random_serial(&rng)?);
    let sig_alg = signing_key.algorithm_id()?;
    let nb = encode_time(not_before_secs)?;
    let na = encode_time(not_after_secs)?;
    let validity = sequence(&[&nb, &na]);
    let ext_refs: Vec<&[u8]> = extensions.iter().map(Vec::as_slice).collect();
    let exts = tlv(TAG_EXTENSIONS, &sequence(&ext_refs));

    let tbs = sequence(&[
        &version,
        &serial,
        &sig_alg,
        issuer_name,
        &validity,
        subject_name,
        subject_spki,
        &exts,
    ]);
    let signature = signing_key.sign(&tbs, &rng)?;
    let sig_bits = whole_bit_string(&signature);
    Ok(sequence(&[&tbs, &sig_alg, &sig_bits]))
}

/// Generates a fresh self-signed ECDSA P-256 CA certificate and PKCS#8 keypair.
///
/// # Errors
///
/// Returns [`NetError`] if key generation or DER assembly fails.
pub fn issue_ca_certificate(
    common_name: &str,
    not_before_secs: i64,
    not_after_secs: i64,
) -> Result<CaMaterial, NetError> {
    let rng = SystemRandom::new();
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng)
        .map_err(|_| NetError::X509("ECDSA P-256 key generation failed".to_owned()))?;
    let keypair =
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref(), &rng)
            .map_err(|err| NetError::X509(format!("generated ECDSA key failed reload: {err}")))?;
    let pub_bytes = keypair.public_key().as_ref().to_vec();
    let spki = ec_p256_spki(&pub_bytes)?;
    let name = common_name_only(common_name)?;
    let signing_key = CaSigningKey::EcdsaP256(keypair);

    let extensions = vec![
        basic_constraints_extension(true)?,
        key_usage_extension(&[KEY_USAGE_KEY_CERT_SIGN, KEY_USAGE_CRL_SIGN])?,
        subject_key_identifier_extension(&pub_bytes)?,
    ];
    let der = assemble_certificate(
        &spki,
        &name,
        &name,
        &signing_key,
        not_before_secs,
        not_after_secs,
        &extensions,
    )?;

    Ok(CaMaterial {
        cert_pem: to_pem("CERTIFICATE", &der),
        key_pem: to_pem("PRIVATE KEY", pkcs8.as_ref()),
    })
}

/// Issues a server-auth ECDSA P-256 leaf certificate under `ca` (either fresh ECDSA P-256 or legacy RSA-2048).
///
/// # Errors
///
/// Returns [`NetError`] if `names` is empty, `ca` cannot be parsed, an IP SAN cannot
/// be parsed, or signing fails.
pub fn issue_leaf_certificate(
    ca: &CaMaterial,
    names: &[&str],
    not_before_secs: i64,
    not_after_secs: i64,
) -> Result<LeafCert, NetError> {
    let Some(&common_name) = names.first() else {
        return Err(NetError::InvalidInput(
            "a leaf certificate needs at least one name".to_owned(),
        ));
    };
    let ca_cert = CertificateDer::from_pem_slice(ca.cert_pem.as_bytes())
        .map_err(|err| NetError::X509(format!("invalid CA certificate PEM: {err}")))?;
    let (ca_subject_der, ca_spki_key_bytes) = subject_name_and_spki_key_bytes(ca_cert.as_ref())?;
    let ca_signing_key = CaSigningKey::from_pem(&ca.key_pem)?;

    let rng = SystemRandom::new();
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng)
        .map_err(|_| NetError::X509("leaf ECDSA P-256 key generation failed".to_owned()))?;
    let leaf_keypair =
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref(), &rng)
            .map_err(|err| NetError::X509(format!("generated leaf key failed reload: {err}")))?;
    let leaf_pub = leaf_keypair.public_key().as_ref();
    let leaf_spki = ec_p256_spki(leaf_pub)?;

    let mut general_names = Vec::with_capacity(names.len());
    for &name in names {
        if let Ok(bytes) = ip_bytes(name) {
            general_names.push(tlv(TAG_GENERAL_NAME_IP, &bytes));
        } else {
            general_names.push(tlv(TAG_GENERAL_NAME_DNS, name.as_bytes()));
        }
    }
    let general_name_refs: Vec<&[u8]> = general_names.iter().map(Vec::as_slice).collect();
    let san_seq = sequence(&general_name_refs);

    let eku_oid = encode_oid(OID_SERVER_AUTH)?;
    let eku_seq = sequence(&[&eku_oid]);

    let ca_sha1 = digest(&SHA1_FOR_LEGACY_USE_ONLY, &ca_spki_key_bytes);
    let aki_id = tlv(TAG_KEY_IDENTIFIER, ca_sha1.as_ref());
    let aki_seq = sequence(&[&aki_id]);

    let extensions = vec![
        basic_constraints_extension(false)?,
        key_usage_extension(&[KEY_USAGE_DIGITAL_SIGNATURE])?,
        extension(OID_EXT_KEY_USAGE, false, &eku_seq)?,
        extension(OID_SUBJECT_ALT_NAME, false, &san_seq)?,
        subject_key_identifier_extension(leaf_pub)?,
        extension(OID_AUTHORITY_KEY_IDENTIFIER, false, &aki_seq)?,
    ];

    let leaf_subject = common_name_only(common_name)?;
    let der = assemble_certificate(
        &leaf_spki,
        &leaf_subject,
        &ca_subject_der,
        &ca_signing_key,
        not_before_secs,
        not_after_secs,
        &extensions,
    )?;

    Ok(LeafCert {
        cert_pem: to_pem("CERTIFICATE", &der),
        key_pem: to_pem("PRIVATE KEY", pkcs8.as_ref()),
    })
}

/// Generates a local CA rooted at `CA_SUBJECT_COMMON_NAME` spanning `now_secs - 1d`..`now_secs + 3650d`.
///
/// # Errors
///
/// Returns [`NetError`] if certificate issuance fails.
pub fn generate_ca(now_secs: i64) -> Result<CaMaterial, NetError> {
    issue_ca_certificate(
        CA_SUBJECT_COMMON_NAME,
        now_secs - SECONDS_PER_DAY,
        now_secs + CA_VALIDITY_DAYS * SECONDS_PER_DAY,
    )
}

/// Mints a leaf certificate under `ca` spanning `now_secs - 1d`..`now_secs + 397d`.
///
/// # Errors
///
/// Returns [`NetError`] if `names` is empty or signing fails.
pub fn mint_leaf(ca: &CaMaterial, names: &[&str], now_secs: i64) -> Result<LeafCert, NetError> {
    issue_leaf_certificate(
        ca,
        names,
        now_secs - SECONDS_PER_DAY,
        now_secs + LEAF_VALIDITY_DAYS * SECONDS_PER_DAY,
    )
}

/// Returns `true` when both PEM halves parse cleanly as an X.509 cert and supported CA signing key.
#[must_use]
pub fn ca_parses(ca: &CaMaterial) -> bool {
    let Ok(cert) = CertificateDer::from_pem_slice(ca.cert_pem.as_bytes()) else {
        return false;
    };
    if subject_name_and_spki_key_bytes(cert.as_ref()).is_err() {
        return false;
    }
    CaSigningKey::from_pem(&ca.key_pem).is_ok()
}

/// Loads the persisted CA if valid, otherwise generates, persists, and returns a new CA.
///
/// # Errors
///
/// Returns [`NetError`] if reading/writing the CA store fails or generation fails.
pub fn ensure_ca<F>(store: &dyn CaStore, generate: F) -> Result<CaMaterial, NetError>
where
    F: FnOnce() -> Result<CaMaterial, NetError>,
{
    if let Some(existing) = store.load_ca()?
        && ca_parses(&existing)
    {
        return Ok(existing);
    }
    let ca = generate()?;
    store.write_ca(&ca)?;
    Ok(ca)
}

/// Fills `len` cryptographically secure random bytes using `ring::rand::SystemRandom`.
///
/// # Errors
///
/// Returns [`NetError::X509`] if the platform RNG fails.
pub fn random_bytes(len: usize) -> Result<Vec<u8>, NetError> {
    let mut out = vec![0u8; len];
    SystemRandom::new()
        .fill(&mut out)
        .map_err(|_| NetError::X509("random number generation failed".to_owned()))?;
    Ok(out)
}

/// The SHA-512 of `data`, the digest a package registry publishes for its tarballs.
#[must_use]
pub fn sha512(data: &[u8]) -> Vec<u8> {
    ring::digest::digest(&ring::digest::SHA512, data)
        .as_ref()
        .to_vec()
}

pub fn decode_base64url(input: &str) -> Result<Vec<u8>, NetError> {
    fn sextet(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'-' | b'+' => Some(62),
            b'_' | b'/' => Some(63),
            _ => None,
        }
    }

    let trimmed = input.trim_end_matches('=');
    let rem = trimmed.len() % 4;
    if rem == 1 {
        return Err(NetError::InvalidInput(
            "invalid base64url length".to_owned(),
        ));
    }
    let mut out = Vec::with_capacity((trimmed.len() / 4) * 3 + 2);
    let bytes = trimmed.as_bytes();
    let mut i = 0;
    while i + 4 <= bytes.len() {
        let a = sextet(bytes[i])
            .ok_or_else(|| NetError::InvalidInput("invalid base64url character".to_owned()))?;
        let b = sextet(bytes[i + 1])
            .ok_or_else(|| NetError::InvalidInput("invalid base64url character".to_owned()))?;
        let c = sextet(bytes[i + 2])
            .ok_or_else(|| NetError::InvalidInput("invalid base64url character".to_owned()))?;
        let d = sextet(bytes[i + 3])
            .ok_or_else(|| NetError::InvalidInput("invalid base64url character".to_owned()))?;
        out.push((a << 2) | (b >> 4));
        out.push((b << 4) | (c >> 2));
        out.push((c << 6) | d);
        i += 4;
    }
    match bytes.len() - i {
        2 => {
            let a = sextet(bytes[i])
                .ok_or_else(|| NetError::InvalidInput("invalid base64url character".to_owned()))?;
            let b = sextet(bytes[i + 1])
                .ok_or_else(|| NetError::InvalidInput("invalid base64url character".to_owned()))?;
            out.push((a << 2) | (b >> 4));
        }
        3 => {
            let a = sextet(bytes[i])
                .ok_or_else(|| NetError::InvalidInput("invalid base64url character".to_owned()))?;
            let b = sextet(bytes[i + 1])
                .ok_or_else(|| NetError::InvalidInput("invalid base64url character".to_owned()))?;
            let c = sextet(bytes[i + 2])
                .ok_or_else(|| NetError::InvalidInput("invalid base64url character".to_owned()))?;
            out.push((a << 2) | (b >> 4));
            out.push((b << 4) | (c >> 2));
        }
        _ => {}
    }
    Ok(out)
}

/// Verifies an RS256 (RSASSA-PKCS1-v1_5 + SHA-256) JWT signature against a raw JWK RSA public key
/// (`n` and `e` in unpadded or padded base64url encoding).
///
/// # Errors
///
/// Returns [`NetError::InvalidInput`] if `n_b64url`, `e_b64url`, or `sig_b64url` is not valid
/// base64url or yields an empty modulus/exponent.
pub fn verify_rs256_jwk(
    n_b64url: &str,
    e_b64url: &str,
    message: &[u8],
    sig_b64url: &str,
) -> Result<bool, NetError> {
    let n = decode_base64url(n_b64url)?;
    let e = decode_base64url(e_b64url)?;
    let sig = decode_base64url(sig_b64url)?;
    if n.is_empty() || e.is_empty() {
        return Err(NetError::InvalidInput(
            "JWK RSA modulus or exponent cannot be empty".to_owned(),
        ));
    }
    let pk = ring::signature::RsaPublicKeyComponents { n: &n, e: &e };
    Ok(pk
        .verify(&ring::signature::RSA_PKCS1_2048_8192_SHA256, message, &sig)
        .is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn extract_serial_bytes(cert_der: &[u8]) -> Vec<u8> {
        let outer = read_element(cert_der, 0).unwrap();
        let tbs = read_element(cert_der, outer.content_start).unwrap();
        let mut cur = read_element(cert_der, tbs.content_start).unwrap();
        if cur.tag == TAG_VERSION {
            cur = read_element(cert_der, cur.end).unwrap();
        }
        assert_eq!(cur.tag, TAG_INTEGER);
        cert_der[cur.content_start..cur.end].to_vec()
    }

    fn extract_validity_raw(cert_der: &[u8]) -> ((u8, String), (u8, String)) {
        let outer = read_element(cert_der, 0).unwrap();
        let tbs = read_element(cert_der, outer.content_start).unwrap();
        let mut cur = read_element(cert_der, tbs.content_start).unwrap();
        if cur.tag == TAG_VERSION {
            cur = read_element(cert_der, cur.end).unwrap();
        }
        // serial -> sig_alg -> issuer -> validity
        for _ in 0..3 {
            cur = read_element(cert_der, cur.end).unwrap();
        }
        let validity = read_element(cert_der, cur.start).unwrap();
        assert_eq!(validity.tag, TAG_SEQUENCE);
        let nb = read_element(cert_der, validity.content_start).unwrap();
        let na = read_element(cert_der, nb.end).unwrap();
        (
            (
                nb.tag,
                String::from_utf8(cert_der[nb.content_start..nb.end].to_vec()).unwrap(),
            ),
            (
                na.tag,
                String::from_utf8(cert_der[na.content_start..na.end].to_vec()).unwrap(),
            ),
        )
    }

    fn to_hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn ip_bytes_encodes_ipv4_ipv6_and_rejects_hostnames() {
        assert_eq!(to_hex(&ip_bytes("127.0.0.1").unwrap()), "7f000001");
        assert_eq!(to_hex(&ip_bytes("192.168.10.255").unwrap()), "c0a80aff");
        assert_eq!(
            to_hex(&ip_bytes("::1").unwrap()),
            "00000000000000000000000000000001"
        );
        assert_eq!(
            to_hex(&ip_bytes("::").unwrap()),
            "00000000000000000000000000000000"
        );
        assert_eq!(
            to_hex(&ip_bytes("fe80::1:2").unwrap()),
            "fe800000000000000000000000010002"
        );
        assert_eq!(
            to_hex(&ip_bytes("2001:db8:0:0:0:0:0:1").unwrap()),
            "20010db8000000000000000000000001"
        );
        assert_eq!(
            to_hex(&ip_bytes("::ffff:1.2.3.4").unwrap()),
            "00000000000000000000ffff01020304"
        );
        let err = ip_bytes("example.com").unwrap_err().to_string();
        assert!(err.contains("not an IP address"));
    }

    #[test]
    fn dates_before_2050_are_utctime_and_2050_onward_are_generalized_time() {
        // 2026-01-01T00:00:00Z = 1767225600
        let now = 1_767_225_600;
        // 2060-06-15T12:30:45Z = 2854528245
        let far_future = 2_854_528_245;
        let ca = issue_ca_certificate("test CA", now, far_future).unwrap();
        let der = CertificateDer::from_pem_slice(ca.cert_pem.as_bytes()).unwrap();
        let ((nb_tag, nb_str), (na_tag, na_str)) = extract_validity_raw(der.as_ref());
        assert_eq!(nb_tag, TAG_UTC_TIME);
        assert_eq!(nb_str, "260101000000Z");
        assert_eq!(na_tag, TAG_GENERALIZED_TIME);
        assert_eq!(na_str, "20600615123045Z");
    }

    #[test]
    fn serial_numbers_are_distinct_and_positive() {
        let now = 1_767_225_600;
        let end = now + SECONDS_PER_DAY;
        let a = issue_ca_certificate("a", now, end).unwrap();
        let b = issue_ca_certificate("a", now, end).unwrap();
        let sa = extract_serial_bytes(
            CertificateDer::from_pem_slice(a.cert_pem.as_bytes())
                .unwrap()
                .as_ref(),
        );
        let sb = extract_serial_bytes(
            CertificateDer::from_pem_slice(b.cert_pem.as_bytes())
                .unwrap()
                .as_ref(),
        );
        assert_ne!(sa, sb);
        assert!(sa[0] < 0x80);
        assert!(sb[0] < 0x80);
    }

    #[test]
    fn refuses_leaf_with_no_names() {
        let now = 1_767_225_600;
        let ca = issue_ca_certificate("test CA", now, now + SECONDS_PER_DAY).unwrap();
        let err = issue_leaf_certificate(&ca, &[], now, now + SECONDS_PER_DAY)
            .unwrap_err()
            .to_string();
        assert!(err.contains("at least one name"));
    }

    #[test]
    fn leaf_cache_reuses_per_host_and_ensure_ca_repairs_broken_material() {
        struct MemCaStore {
            ca: RefCell<Option<CaMaterial>>,
            writes: RefCell<usize>,
        }
        impl CaStore for MemCaStore {
            fn load_ca(&self) -> io::Result<Option<CaMaterial>> {
                Ok(self.ca.borrow().clone())
            }
            fn write_ca(&self, ca: &CaMaterial) -> io::Result<()> {
                *self.writes.borrow_mut() += 1;
                *self.ca.borrow_mut() = Some(ca.clone());
                Ok(())
            }
        }

        let now = 1_767_225_600;
        let store = MemCaStore {
            ca: RefCell::new(Some(CaMaterial {
                cert_pem: "not a cert".to_owned(),
                key_pem: "not a key".to_owned(),
            })),
            writes: RefCell::new(0),
        };
        let ca = ensure_ca(&store, || generate_ca(now)).unwrap();
        assert!(ca_parses(&ca));
        assert_eq!(*store.writes.borrow(), 1);

        // Second load reuses persisted CA without regenerating.
        let ca2 = ensure_ca(&store, || unreachable!("should load persisted CA")).unwrap();
        assert_eq!(ca2, ca);
        assert_eq!(*store.writes.borrow(), 1);

        let cache = LeafCache::with_clock(ca, move || now);
        let first = cache.get_or_mint("api.anthropic.com").unwrap();
        let second = cache.get_or_mint("api.anthropic.com").unwrap();
        assert_eq!(first, second);
    }

    #[cfg(unix)]
    #[test]
    fn fs_ca_store_persists_with_0600_key_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "agent-shim-x509-test-{}-{}",
            std::process::id(),
            now_unix_secs()
        ));
        let store = FsCaStore {
            ca_dir: dir.clone(),
            ca_cert_file: dir.join("ca.pem"),
            ca_key_file: dir.join("ca.key"),
        };
        assert!(store.load_ca().unwrap().is_none());

        let ca = ensure_ca(&store, || generate_ca(1_767_225_600)).unwrap();
        assert_eq!(store.load_ca().unwrap().as_ref(), Some(&ca));
        let mode = fs::metadata(&store.ca_key_file)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn random_bytes_and_rs256_jwk_verification_work() {
        fn encode_base64url(data: &[u8]) -> String {
            const URL: &[u8; 64] =
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
            let mut out = String::new();
            for chunk in data.chunks(3) {
                let b0 = chunk[0];
                let b1 = *chunk.get(1).unwrap_or(&0);
                let b2 = *chunk.get(2).unwrap_or(&0);
                let triple = (u32::from(b0) << 16) | (u32::from(b1) << 8) | u32::from(b2);
                out.push(char::from(URL[((triple >> 18) & 0x3f) as usize]));
                out.push(char::from(URL[((triple >> 12) & 0x3f) as usize]));
                if chunk.len() > 1 {
                    out.push(char::from(URL[((triple >> 6) & 0x3f) as usize]));
                }
                if chunk.len() > 2 {
                    out.push(char::from(URL[(triple & 0x3f) as usize]));
                }
            }
            out
        }

        let rnd = random_bytes(32).unwrap();
        assert_eq!(rnd.len(), 32);

        // Synthetic test-only RSA-2048 private key matching tls.rs fixture.
        const TEST_RSA_KEY_PEM: &str = "\
-----BEGIN PRIVATE KEY-----
MIIEvwIBADANBgkqhkiG9w0BAQEFAASCBKkwggSlAgEAAoIBAQC3M8eJMdhlUfHP
Op7VOuiEXYQLkzWTvCSRCZan/urD6C9tycr9qnHP6yHmGakS8nHtRx0+i5kG9pcU
L6gKa9FFLtziUal9N1zS5B3SdyWo6kRNtWaGYP7GXtJlvH2qvYY/wCeC6pzgqBtp
de6O/VwCog5eR0SMPRJ3wsiyVy0lJDV3mh8xmij2lNPEgeuB7yV/uz8pgv8K/J+I
6XRTCi3WLSzSfbifjVMIorlzN6VCVRWCaokSi25+rkppPLrENYDITbOM7tRfsaj9
igm1nKFO3nJ0j4z/TT53lopQqp/2Xdz1qqykptkS2kS2m3kNnPZ5K+1dQcLX1n+J
ko1bFOaVAgMBAAECggEAT6O9PolCGk2EkkLX8DbTBFOIxuVgGZBkzv39lZst4CsL
jyz1Rs90+V8sVdRa2Oc3GmBbOKjDxbClnXtYD+utxebo06OPS+Uov261/huYbfUk
6ykL4CfDKWXoDZzifjo0ZXs5UeJ+fvTlMbO4GEXQXT6og1h01ofoAtLUnx5hfC6k
hnoJEqTUO9tk7/T8/6qyLNHJSFJBvTqkhecAHeQsRYWB/R8yKyzf5TdnOmOS1Oi+
R9Ogflz29BNzLVdMrj09vEMUl/4OXGYYN1Tt6my005decJUxDcSbwfjjbmZ46dcS
60YAOjpohoLqP94D5JnNN5/KOnUTjWeTBOsb+nUxQwKBgQDfJfHdq5fPqVpkxkma
iMbOvhOPr8jB/azJ9Jjl9e3F/qTDpHRfmj5+v6Cbrc/VCMDrwjajkaYmccQ1xBG7
S4DpfUnuYicevsaBGe98k1FuTWqNpq9RXdICFSeUzv9oWJ/ZnwXMRPKMJlFiGEKo
6XJ0jwjjOfhwKFVMTGxLKzVHLwKBgQDSLFfjBeZlLLiZnk1Vm8jjlfP93cnD7bEn
AgonB0NJG936TH36+hNIz9GsrZl5yVdkAUBjaYKzQ4WRbYvYqWCmksNjcjzyttgg
nsjwJ2fSNnr/KhUJXDsqyQAKIXj5mkPN5aBUZDo3s0cm6Y4vqK+20IFBtmvOR8x/
P+FFcHK9ewKBgQCiGtWWnAX/tF5XYPitS3lpTQm20xM7YcY5O/gq7joaIH+fJIPp
w4ps11acYWrerqo/WmoI71DNEs5f5Jyg/BudAwhHJYSXwC1CMg4Y6Ig6YgDrAFDS
Ah8Cpk2Hu8wtCFyvYed7Wgb9KwTqBwe930DnTdU+BKnnCFXWxJnTDYN5vwKBgQCp
FSuPZIu6EYRhcc1ddfrjvRuRvQA5M9w1OZrZUyp6goTOfQNNCirBhQ92ECNMqwI3
Xhpi39taRJQML0k2gO1UlPXD53/I8/hkJdoZ+lm38ER7S2upIB4piZMSk2MzyzuJ
RZb6zbdYYE55q6PMC7VxKcUTDKMmTPTj2oxsxM5KSQKBgQDantXuY4lUNmPYpGYr
LnXiec+n/VSbMSoReZ099ynEKsoz9prL53916sXoBntCdEGppSxO8ar1MiGHhCKM
HNilz6dx0l/im/013R8MbPElCUaCzKbQF6VEOrLgvn9dTzx5tfQzSg3civkF9Myd
kSnksCVJQFm5tUji/iM4qh3crg==
-----END PRIVATE KEY-----
";
        let PrivateKeyDer::Pkcs8(pkcs8) =
            PrivateKeyDer::from_pem_slice(TEST_RSA_KEY_PEM.as_bytes()).unwrap()
        else {
            panic!("expected pkcs8");
        };
        let kp = rsa::KeyPair::from_pkcs8(pkcs8.secret_pkcs8_der()).unwrap();
        let msg = b"header.payload";
        let rng = SystemRandom::new();
        let mut sig = vec![0u8; kp.public().modulus_len()];
        kp.sign(&RSA_PKCS1_SHA256, &rng, msg, &mut sig).unwrap();

        let pub_der = kp.public().as_ref();
        let seq = read_element(pub_der, 0).unwrap();
        let n_el = read_element(pub_der, seq.content_start).unwrap();
        let e_el = read_element(pub_der, n_el.end).unwrap();
        fn trim_zero(b: &[u8]) -> &[u8] {
            if b.len() > 1 && b[0] == 0 { &b[1..] } else { b }
        }
        let n_b64 = encode_base64url(trim_zero(&pub_der[n_el.content_start..n_el.end]));
        let e_b64 = encode_base64url(trim_zero(&pub_der[e_el.content_start..e_el.end]));
        let sig_b64 = encode_base64url(&sig);

        assert!(verify_rs256_jwk(&n_b64, &e_b64, msg, &sig_b64).unwrap());
        assert!(!verify_rs256_jwk(&n_b64, &e_b64, b"tampered", &sig_b64).unwrap());
        assert!(verify_rs256_jwk("!", &e_b64, msg, &sig_b64).is_err());
    }
}
