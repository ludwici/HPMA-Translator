use apksig::{
    apk_signer::{ApkSignerBuilder, SignerConfigBuilder},
    apk_verifier::Builder as ApkVerifierBuilder,
    key_config::PrivateKey,
};
use p256::{ecdsa::SigningKey, pkcs8::DecodePrivateKey};
use sha2::{Digest, Sha256};
use std::{error::Error, fs::{self, File}, io::{self, BufReader, Write}, path::{Path, PathBuf}};
use crate::progress::Reporter;

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

fn failure(error: impl std::fmt::Debug) -> io::Error {
    io::Error::other(format!("{error:?}"))
}

fn identity_path() -> Result<PathBuf> {
    let root = std::env::var_os("LOCALAPPDATA").ok_or_else(|| io::Error::other("LOCALAPPDATA is not set"))?;
    Ok(PathBuf::from(root).join("HPMA-Translator").join("signing-identity.json"))
}

fn load_identity(path: &Path) -> Result<(SigningKey, Vec<u8>)> {
    let file = File::open(path)?;
    let value: serde_json::Value = serde_json::from_reader(BufReader::new(file))?;
    let key: Vec<u8> = serde_json::from_value(value.get("private_key_pkcs8").ok_or_else(|| io::Error::other("Missing private key"))?.clone())?;
    let cert: Vec<u8> = serde_json::from_value(value.get("certificate_der").ok_or_else(|| io::Error::other("Missing certificate"))?.clone())?;
    let key = SigningKey::from_pkcs8_der(&key).map_err(failure)?;
    Ok((key, cert))
}

fn identity(path: &Path) -> Result<(SigningKey, Vec<u8>)> {
    match load_identity(path) {
        Ok(value) => return Ok(value),
        Err(error) if error.downcast_ref::<io::Error>().is_some_and(|e| e.kind() == io::ErrorKind::NotFound) => {}
        Err(error) => return Err(error),
    }
    let parent = path.parent().ok_or_else(|| io::Error::other("Invalid identity path"))?;
    fs::create_dir_all(parent)?;
    let rcgen::CertifiedKey { cert, key_pair } = rcgen::generate_simple_self_signed(vec!["HPMA Translator Local Test".to_owned()]).map_err(failure)?;
    let value = serde_json::json!({
        "private_key_pkcs8": key_pair.serialize_der(),
        "certificate_der": cert.der().as_ref()
    });
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer(tmp.as_file_mut(), &value)?;
    tmp.flush()?;
    tmp.as_file_mut().sync_all()?;
    match tmp.persist_noclobber(path) {
        Ok(_) => {}
        Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.error.into()),
    }
    load_identity(path)
}

fn alignment(path: &Path) -> Result<()> {
    let mut archive = zip::ZipArchive::new(BufReader::new(File::open(path)?))?;
    for i in 0..archive.len() {
        let entry = archive.by_index_raw(i)?;
        if entry.is_dir() || entry.compression() != zip::CompressionMethod::Stored {
            continue;
        }
        let multiple = if entry.name().starts_with("lib/") && entry.name().ends_with(".so") { 16384 } else { 4 };
        if entry.data_start() % multiple != 0 {
            return Err(io::Error::other(format!("APK entry alignment failed: {} (expected {multiple})", entry.name())).into());
        }
    }
    Ok(())
}

fn sign_with_identity(input: &Path, output: &Path, key_path: &Path, progress: &mut Reporter<'_>) -> Result<serde_json::Value> {
    if output.exists() {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, "Output APK already exists").into());
    }
    progress("Подготовка локального сертификата", 0, 0);
    let (key, cert) = identity(key_path)?;
    let fingerprint = format!("{:x}", Sha256::digest(&cert));
    let config = SignerConfigBuilder::from_private_key("HPMA Translator Local Test", PrivateKey::EcP256(Box::new(key)), vec![cert], false).map_err(failure)?.build();
    let parent = output.parent().ok_or_else(|| io::Error::other("Invalid APK output path"))?;
    let temp = tempfile::tempdir_in(parent)?;
    let signed = temp.path().join("signed.apk");
    progress("Выравнивание APK и создание цифровой подписи", 0, 0);
    let mut signer = ApkSignerBuilder::new(vec![config]).map_err(failure)?
        .set_input_apk_file(input)
        .set_output_apk_file(&signed)
        .set_alignment_preserved(false)
        .set_library_page_alignment_bytes(16384)
        .set_v1_signing_enabled(true).map_err(failure)?
        .set_v2_signing_enabled(true).map_err(failure)?
        .set_v3_signing_enabled(true).map_err(failure)?
        .set_v4_signing_enabled(false).map_err(failure)?
        .build().map_err(failure)?;
    signer.sign().map_err(failure)?;
    drop(signer);
    progress("Проверка выравнивания APK (4 байта / 16 КиБ)", 0, 0);
    alignment(&signed)?;
    progress("Проверка цифровой подписи APK", 0, 0);
    let verified = ApkVerifierBuilder::from_file(&signed).build().verify().map_err(failure)?;
    if !verified.is_verified() || !(verified.is_verified_using_v2_scheme() || verified.is_verified_using_v3_scheme()) {
        return Err(io::Error::other("APK signature verification failed").into());
    }
    let report = serde_json::json!({
        "apk_signed": true,
        "signature_verified": true,
        "certificate_sha256": fingerprint,
        "alignment_verified": true,
        "native_library_alignment": 16384,
        "v1_verified": verified.is_verified_using_v1_scheme(),
        "v2_verified": verified.is_verified_using_v2_scheme(),
        "v3_verified": verified.is_verified_using_v3_scheme()
    });
    fs::rename(&signed, output)?;
    Ok(report)
}

pub fn sign(input: &Path, output: &Path, progress: &mut Reporter<'_>) -> Result<serde_json::Value> {
    sign_with_identity(input, output, &identity_path()?, progress)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_is_persistent() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("identity.json");
        let (key, cert) = identity(&path).unwrap();
        let (next, next_cert) = identity(&path).unwrap();
        assert_eq!(cert, next_cert);
        assert_eq!(key.verifying_key(), next.verifying_key());
    }

    #[test]
    fn signing_android_fixture() {
        let Some(path) = std::env::var_os("HPMA_SIGN_TEST_APK") else { return; };
        let path = PathBuf::from(path);
        let output = path.with_file_name("hpma-fixture-signed.apk");
        let temp = tempfile::tempdir().unwrap();
        let report = sign_with_identity(&path, &output, &temp.path().join("identity.json"), &mut |_, _, _| {}).unwrap();
        assert_eq!(report["signature_verified"], true);
        assert_eq!(report["alignment_verified"], true);
    }
}
