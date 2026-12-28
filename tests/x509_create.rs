use assert_cmd::cargo::cargo_bin_cmd;
use aws_lc_rs::signature::{UnparsedPublicKey, ECDSA_P256_SHA256_ASN1};
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, DnValue, IsCa, KeyIdMethod,
    KeyPair, PKCS_ECDSA_P256_SHA256,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use tempfile::{tempdir, TempDir};
use x509_parser::extensions::ParsedExtension;
use x509_parser::parse_x509_certificate;
use x509_parser::pem::parse_x509_pem;
use x509_parser::prelude::X509Certificate;

const EC_PUBLIC_KEY: &str = "1.2.840.10045.2.1";
const P256_CURVE: &str = "1.2.840.10045.3.1.7";
const ECDSA_WITH_SHA256: &str = "1.2.840.10045.4.3.2";

const AUTHORITY_KEY_IDENTIFIER: &str = "2.5.29.35";
const SUBJECT_KEY_IDENTIFIER: &str = "2.5.29.14";
const KEY_USAGE: &str = "2.5.29.15";
const EXTENDED_KEY_USAGE: &str = "2.5.29.37";
const BASIC_CONSTRAINTS: &str = "2.5.29.19";

// BIT STRING with only digitalSignature set
const DIGITAL_SIGNATURE: [u8; 4] = [0x03, 0x02, 0x07, 0x80];
// SEQUENCE { id-kp-clientAuth }
const CLIENT_AUTH: [u8; 12] = [
    0x30, 0x0a, 0x06, 0x08, 0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x02,
];
// SEQUENCE { cA TRUE }, without a path length
const CA_WITHOUT_PATH_LENGTH: [u8; 5] = [0x30, 0x03, 0x01, 0x01, 0xff];

// 2024-01-02T00:00:00Z and 2034-05-06T00:00:00Z
const NOT_BEFORE: i64 = 1_704_153_600;
const NOT_AFTER: i64 = 2_030_486_400;

// Differs from every identifier that can be derived from the CA key
const CA_KEY_IDENTIFIER: [u8; 20] = [0xa5; 20];

#[test]
fn x509_create_generates_a_p256_key() {
    let dir = tempdir().unwrap();

    let der = create(&dir, "device", &[]).der();

    let cert = parse(&der);
    let algorithm = &cert.public_key().algorithm;
    let curve = algorithm.parameters.as_ref().unwrap().as_oid().unwrap();
    assert_eq!(
        (algorithm.algorithm.to_id_string(), curve.to_id_string()),
        (EC_PUBLIC_KEY.to_string(), P256_CURVE.to_string())
    );
}

#[test]
fn x509_create_saves_the_private_key_of_the_certificate() {
    let dir = tempdir().unwrap();

    let created = create(&dir, "device", &[]);

    let key = KeyPair::from_pem(&fs::read_to_string(&created.private_key).unwrap()).unwrap();
    let der = created.der();
    assert_eq!(
        key.public_key_raw(),
        parse(&der).public_key().subject_public_key.data.as_ref()
    );
}

#[test]
fn x509_create_without_signer_is_self_signed() {
    let dir = tempdir().unwrap();

    let der = create(&dir, "device", &[]).der();

    let cert = parse(&der);
    assert_eq!(cert.issuer().as_raw(), cert.subject().as_raw());
    assert_signed_by(&cert, &cert);
}

#[test]
fn x509_create_sets_subject_and_validity() {
    let dir = tempdir().unwrap();

    let der = create(&dir, "device", &[]).der();

    let cert = parse(&der);
    assert_eq!(cert.subject().to_string(), "CN=device");
    assert_eq!(cert.validity().not_before.timestamp(), NOT_BEFORE);
    assert_eq!(cert.validity().not_after.timestamp(), NOT_AFTER);
}

#[test]
fn x509_create_without_is_ca_has_no_ca_extensions() {
    let dir = tempdir().unwrap();

    let der = create(&dir, "device", &[]).der();

    let cert = parse(&der);
    assert_eq!(
        extensions(&cert),
        [
            authority_key_identifier(&derived_key_identifier(&cert)),
            extension(KEY_USAGE, true, &DIGITAL_SIGNATURE),
            extension(EXTENDED_KEY_USAGE, false, &CLIENT_AUTH),
        ]
    );
}

#[test]
fn x509_create_with_is_ca_adds_the_ca_extensions() {
    let dir = tempdir().unwrap();

    let der = create(&dir, "ca", &["--is-ca"]).der();

    let cert = parse(&der);
    let key_identifier = derived_key_identifier(&cert);
    assert_eq!(
        extensions(&cert),
        [
            authority_key_identifier(&key_identifier),
            extension(KEY_USAGE, true, &DIGITAL_SIGNATURE),
            extension(EXTENDED_KEY_USAGE, false, &CLIENT_AUTH),
            subject_key_identifier(&key_identifier),
            extension(BASIC_CONSTRAINTS, true, &CA_WITHOUT_PATH_LENGTH),
        ]
    );
}

#[test]
fn x509_create_with_signer_files_chains_to_a_created_ca() {
    let dir = tempdir().unwrap();
    let ca = create(&dir, "ca", &["--is-ca"]);

    let der = create(&dir, "device", &ca.as_signer_files()).der();

    assert_issued_by(&der, &ca.der());
}

#[test]
fn x509_create_with_signer_files_chains_to_an_external_ca() {
    let dir = tempdir().unwrap();
    let ca = external_ca(&dir);

    let der = create(&dir, "device", &ca.as_signer_files()).der();

    assert_issued_by(&der, &ca.der());
}

#[test]
fn x509_create_with_signer_name_chains_to_an_external_ca() {
    let dir = tempdir().unwrap();
    let ca = external_ca(&dir);
    let config = json!({
        "version": 2,
        "profiles": { "test": { "api_version": 2 } },
        "signing_key_pairs": {},
        "certificate_authorities": {
            "test-ca": { "private_key": ca.private_key, "certificate": ca.certificate }
        }
    });
    fs::write(dir.path().join("config.json"), config.to_string()).unwrap();

    let der = create(&dir, "device", &["--signer", "test-ca"]).der();

    assert_issued_by(&der, &ca.der());
}

#[test]
fn x509_create_with_signer_uses_the_key_identifier_of_the_ca_certificate() {
    let dir = tempdir().unwrap();
    let ca = external_ca(&dir);

    let der = create(&dir, "device", &ca.as_signer_files()).der();

    assert_eq!(
        extensions(&parse(&der))[0],
        authority_key_identifier(&CA_KEY_IDENTIFIER)
    );
}

struct Created {
    certificate: PathBuf,
    private_key: PathBuf,
}

impl Created {
    fn der(&self) -> Vec<u8> {
        let pem = fs::read(&self.certificate).unwrap();
        parse_x509_pem(&pem).unwrap().1.contents
    }

    fn as_signer_files(&self) -> [&str; 4] {
        [
            "--signer-key",
            self.private_key.to_str().unwrap(),
            "--signer-cert",
            self.certificate.to_str().unwrap(),
        ]
    }
}

fn create(dir: &TempDir, common_name: &str, args: &[&str]) -> Created {
    let dir = dir.path().to_str().unwrap();
    let assert = cargo_bin_cmd!("peridio")
        .args(["--profile", "test"])
        .args(["--config-directory", dir])
        .args(["x509", "create"])
        .args(["--common-name", common_name])
        .args(["--start-date", "2024-01-02"])
        .args(["--end-date", "2034-05-06"])
        .args(["--out", dir])
        .args(args)
        .assert()
        .success();

    let output: Value = serde_json::from_slice(&assert.get_output().stdout).unwrap();
    Created {
        certificate: output["certificate"].as_str().unwrap().into(),
        private_key: output["private_key"].as_str().unwrap().into(),
    }
}

// A CA this CLI did not create: several name attributes, one of them not a
// UTF8String, and a subject key identifier that is not derived from the key.
fn external_ca(dir: &TempDir) -> Created {
    let mut name = DistinguishedName::new();
    name.push(
        DnType::CountryName,
        DnValue::PrintableString("US".try_into().unwrap()),
    );
    name.push(DnType::OrganizationName, "Example Org");
    name.push(DnType::CommonName, "External CA");

    let mut params = CertificateParams::default();
    params.distinguished_name = name;
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(1));
    params.key_identifier_method = KeyIdMethod::PreSpecified(CA_KEY_IDENTIFIER.to_vec());
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
    let certificate = params.self_signed(&key).unwrap();

    Created {
        certificate: write(dir.path(), "external-ca.pem", &certificate.pem()),
        private_key: write(dir.path(), "external-ca-key.pem", &key.serialize_pem()),
    }
}

fn write(dir: &Path, name: &str, content: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, content).unwrap();
    path
}

fn parse(der: &[u8]) -> X509Certificate<'_> {
    parse_x509_certificate(der).unwrap().1
}

fn assert_issued_by(der: &[u8], ca_der: &[u8]) {
    let (cert, ca) = (parse(der), parse(ca_der));

    assert_eq!(cert.issuer().as_raw(), ca.subject().as_raw());
    assert_eq!(
        extensions(&cert)[0],
        authority_key_identifier(&key_identifier(&ca))
    );
    assert_signed_by(&cert, &ca);
}

fn assert_signed_by(cert: &X509Certificate, issuer: &X509Certificate) {
    assert_eq!(
        cert.signature_algorithm.algorithm.to_id_string(),
        ECDSA_WITH_SHA256
    );
    UnparsedPublicKey::new(
        &ECDSA_P256_SHA256_ASN1,
        &issuer.public_key().subject_public_key.data,
    )
    .verify(cert.tbs_certificate.as_ref(), &cert.signature_value.data)
    .expect("the certificate is not signed by the issuer's key");
}

fn key_identifier(cert: &X509Certificate) -> Vec<u8> {
    cert.iter_extensions()
        .find_map(|extension| match extension.parsed_extension() {
            ParsedExtension::SubjectKeyIdentifier(id) => Some(id.0.to_vec()),
            _ => None,
        })
        .unwrap()
}

fn derived_key_identifier(cert: &X509Certificate) -> Vec<u8> {
    Sha256::digest(cert.public_key().raw)[..20].to_vec()
}

type Extension = (String, bool, Vec<u8>);

fn extensions(cert: &X509Certificate) -> Vec<Extension> {
    cert.iter_extensions()
        .map(|e| extension(&e.oid.to_id_string(), e.critical, e.value))
        .collect()
}

fn extension(oid: &str, critical: bool, value: &[u8]) -> Extension {
    (oid.to_string(), critical, value.to_vec())
}

fn authority_key_identifier(id: &[u8]) -> Extension {
    // SEQUENCE { [0] keyIdentifier }
    let value = [&[0x30, 0x16, 0x80, 0x14], id].concat();
    extension(AUTHORITY_KEY_IDENTIFIER, false, &value)
}

fn subject_key_identifier(id: &[u8]) -> Extension {
    // OCTET STRING
    let value = [&[0x04, 0x14], id].concat();
    extension(SUBJECT_KEY_IDENTIFIER, false, &value)
}
