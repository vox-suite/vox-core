//! The write path only has an ML-KEM public key. A different random DEK protects every entry.
use super::*;
use aws_lc_rs::kem::{EncapsulationKey, ML_KEM_768};
use base64::{Engine, engine::general_purpose::STANDARD};
use ring::{
    aead, hkdf, hmac,
    rand::{SecureRandom, SystemRandom},
};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

pub(crate) struct Sealer {
    public: EncapsulationKey,
    kid: String,
    retry_key: hmac::Key,
}
fn failure<T>(_: T) -> StorageError {
    StorageError::Backend
}
fn associated(tenant: Uuid, op: Uuid, kid: &str) -> String {
    format!("vox.kram.v1:{tenant}:{op}:{kid}")
}
fn wrapping_key(shared: &[u8], aad: &[u8]) -> Result<aead::LessSafeKey> {
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, aad).extract(shared);
    let okm = prk
        .expand(&[b"vox.kram.wrap.v1"], &aead::AES_256_GCM)
        .map_err(failure)?;
    Ok(aead::LessSafeKey::new(okm.into()))
}
fn seal(key: aead::LessSafeKey, aad: &[u8], mut body: Vec<u8>) -> Result<String> {
    let mut nonce = [0; 12];
    SystemRandom::new().fill(&mut nonce).map_err(failure)?;
    key.seal_in_place_append_tag(
        aead::Nonce::assume_unique_for_key(nonce),
        aead::Aad::from(aad),
        &mut body,
    )
    .map_err(failure)?;
    Ok(STANDARD.encode([nonce.as_slice(), &body].concat()))
}
impl Sealer {
    pub(crate) fn new(encoded: &str, secret: &[u8; 32]) -> Result<Self> {
        let bytes = STANDARD.decode(encoded.trim()).map_err(failure)?;
        let public = EncapsulationKey::new(&ML_KEM_768, &bytes).map_err(failure)?;
        let kid = hex::encode(Sha256::digest(&bytes));
        let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, b"vox.kram").extract(secret);
        let retry_key = prk
            .expand(&[b"receipt.v1"], hmac::HMAC_SHA256)
            .map_err(failure)?
            .into();
        Ok(Self {
            public,
            kid,
            retry_key,
        })
    }

    pub(super) fn encrypt(&self, tenant: Uuid, mut request: Create) -> Result<(Create, Vec<u8>)> {
        let id = request.operation_id;
        let plaintext = Zeroizing::new(serde_json::to_vec(&request.data).map_err(failure)?);
        // The receipt remains stable across retries, including public-key rotation.
        let mut mac = hmac::Context::with_key(&self.retry_key);
        mac.update(tenant.as_bytes());
        mac.update(id.as_bytes());
        mac.update(&plaintext);
        let fingerprint = mac.sign().as_ref().to_vec();
        let context = associated(tenant, id, &self.kid);
        let aad = context.as_bytes();
        let (kem, shared) = self.public.encapsulate().map_err(failure)?;
        let mut dek = Zeroizing::new([0u8; 32]);
        SystemRandom::new().fill(dek.as_mut()).map_err(failure)?;
        let key = aead::LessSafeKey::new(
            aead::UnboundKey::new(&aead::AES_256_GCM, dek.as_ref()).map_err(failure)?,
        );
        let wrapped = seal(wrapping_key(shared.as_ref(), aad)?, aad, dek.to_vec())?;
        let ciphertext = seal(key, aad, plaintext.to_vec())?;
        request.data = serde_json::from_value(json!({
            "operation_id":id,"key_id":self.kid,"kem":STANDARD.encode(kem.as_ref()),
            "wrapped_key":wrapped,"ciphertext":ciphertext
        }))
        .map_err(failure)?;
        Ok((request, fingerprint))
    }
}

#[cfg(test)]
pub(super) fn recover(
    tenant: Uuid,
    secret: &aws_lc_rs::kem::DecapsulationKey,
    data: &Data,
) -> Result<Data> {
    use aws_lc_rs::kem::Ciphertext;
    let decode = |s: &str| STANDARD.decode(data[s].as_str().unwrap()).map_err(failure);
    let ctx = associated(
        tenant,
        serde_json::from_value(data["operation_id"].clone()).unwrap(),
        data["key_id"].as_str().unwrap(),
    );
    let aad = ctx.as_bytes();
    let open = |key: aead::LessSafeKey, mut b: Vec<u8>| {
        let (n, c) = b.split_at_mut(12);
        key.open_in_place(
            aead::Nonce::try_assume_unique_for_key(n).map_err(failure)?,
            aead::Aad::from(aad),
            c,
        )
        .map(|p| Zeroizing::new(p.to_vec()))
        .map_err(failure)
    };
    let kem = decode("kem")?;
    let shared = secret
        .decapsulate(Ciphertext::from(kem.as_slice()))
        .map_err(failure)?;
    let dek = open(wrapping_key(shared.as_ref(), aad)?, decode("wrapped_key")?)?;
    let key =
        aead::LessSafeKey::new(aead::UnboundKey::new(&aead::AES_256_GCM, &dek).map_err(failure)?);
    serde_json::from_slice(&open(key, decode("ciphertext")?)?).map_err(failure)
}
