use alloy_primitives::{Address, B256, keccak256};
use anyhow::{Context, Result, bail};
use k256::{SecretKey, ecdsa::SigningKey};
use zeroize::Zeroize;

#[derive(Clone)]
pub struct LocalSigner {
    key: SigningKey,
    address: Address,
}

impl LocalSigner {
    pub fn from_hex(mut value: String) -> Result<Self> {
        let clean = value.trim().strip_prefix("0x").unwrap_or(value.trim());
        let mut bytes = hex::decode(clean).context("PRIVATE_KEY is not valid hex")?;
        value.zeroize();
        if bytes.len() != 32 {
            bytes.zeroize();
            bail!("PRIVATE_KEY must be exactly 32 bytes");
        }
        let secret = SecretKey::from_slice(&bytes).context("PRIVATE_KEY is not a valid scalar")?;
        bytes.zeroize();
        let key = SigningKey::from(secret);
        let public = key.verifying_key().to_encoded_point(false);
        let address = Address::from_slice(&keccak256(&public.as_bytes()[1..])[12..]);
        Ok(Self { key, address })
    }

    #[must_use]
    pub const fn address(&self) -> Address {
        self.address
    }

    pub fn sign_hash(&self, hash: B256) -> Result<SignatureParts> {
        let (signature, recovery_id) = self
            .key
            .sign_prehash_recoverable(hash.as_slice())
            .context("local transaction signing failed")?;
        let bytes = signature.to_bytes();
        Ok(SignatureParts {
            y_parity: recovery_id.to_byte() & 1,
            r: B256::from_slice(&bytes[..32]),
            s: B256::from_slice(&bytes[32..]),
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub struct SignatureParts {
    pub y_parity: u8,
    pub r: B256,
    pub s: B256,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_known_key_one_address() {
        let signer = LocalSigner::from_hex(format!("{:064x}", 1)).unwrap();
        assert_eq!(
            signer.address().to_string().to_lowercase(),
            "0x7e5f4552091a69125d5dfcb7b8c2659029395bdf"
        );
    }

    #[test]
    fn rejects_zero_key() {
        assert!(LocalSigner::from_hex("00".repeat(32)).is_err());
    }
}
