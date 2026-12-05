use ring::{
    aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey},
    rand::{SecureRandom, SystemRandom},
};
use serde::{Serialize, de::DeserializeOwned};

use super::{ConnectionError, Result};

pub(super) struct Cipher(LessSafeKey);

impl Cipher {
    pub(super) fn new(key: &[u8; 32]) -> Result<Self> {
        UnboundKey::new(&AES_256_GCM, key)
            .map(|key| Self(LessSafeKey::new(key)))
            .map_err(|_| ConnectionError::Credentials)
    }

    pub(super) fn seal(&self, context: &str, value: &impl Serialize) -> Result<Vec<u8>> {
        let mut nonce = [0u8; 12];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| ConnectionError::Credentials)?;
        let mut encrypted = serde_json::to_vec(value).map_err(|_| ConnectionError::Credentials)?;
        self.0
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(context),
                &mut encrypted,
            )
            .map_err(|_| ConnectionError::Credentials)?;
        Ok([nonce.as_slice(), &encrypted].concat())
    }

    pub(super) fn open<T: DeserializeOwned>(
        &self,
        context: &str,
        mut ciphertext: Vec<u8>,
    ) -> Result<T> {
        let (nonce, body) = ciphertext
            .split_at_mut_checked(12)
            .ok_or(ConnectionError::Credentials)?;
        let nonce: [u8; 12] = (&*nonce)
            .try_into()
            .map_err(|_| ConnectionError::Credentials)?;
        let plaintext = self
            .0
            .open_in_place(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(context),
                body,
            )
            .map_err(|_| ConnectionError::Credentials)?;
        serde_json::from_slice(plaintext).map_err(|_| ConnectionError::Credentials)
    }
}
