use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use x25519_dalek::{PublicKey, StaticSecret};

type HmacSha256 = Hmac<Sha256>;

const PROTOCOL: &[u8] = b"Noise_XX_25519_AESGCM_SHA256";
const HASHLEN: usize = 32;

pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(data);
    let out = hasher.finalize();
    let mut buf = [0u8; 32];
    buf.copy_from_slice(&out);
    buf
}

fn hkdf(chaining_key: &[u8], ikm: &[u8], outputs: usize) -> Vec<[u8; 32]> {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(chaining_key).expect("hmac key");
    mac.update(ikm);
    let temp = mac.finalize().into_bytes();

    let mut out = Vec::with_capacity(outputs);
    let mut previous: Vec<u8> = Vec::new();
    for index in 0..outputs {
        let mut mac = <HmacSha256 as Mac>::new_from_slice(&temp).expect("hmac key");
        mac.update(&previous);
        mac.update(&[(index + 1) as u8]);
        let block = mac.finalize().into_bytes();
        previous = block.to_vec();
        let mut buf = [0u8; 32];
        buf.copy_from_slice(&block);
        out.push(buf);
    }
    out
}

fn nonce_bytes(counter: u64) -> [u8; 12] {
    let mut out = [0u8; 12];
    out[4..].copy_from_slice(&counter.to_be_bytes());
    out
}

pub struct CipherState {
    cipher: Option<Aes256Gcm>,
    nonce: u64,
}

impl CipherState {
    fn empty() -> Self {
        Self {
            cipher: None,
            nonce: 0,
        }
    }

    fn with_key(key: &[u8; 32]) -> Self {
        Self {
            cipher: Some(Aes256Gcm::new_from_slice(key).expect("aes key")),
            nonce: 0,
        }
    }

    pub fn seal(&mut self, ad: &[u8], plaintext: &[u8]) -> Vec<u8> {
        match self.cipher.as_ref() {
            None => plaintext.to_vec(),
            Some(cipher) => {
                let nonce = nonce_bytes(self.nonce);
                self.nonce += 1;
                cipher
                    .encrypt(
                        Nonce::from_slice(&nonce),
                        Payload {
                            msg: plaintext,
                            aad: ad,
                        },
                    )
                    .expect("aes-gcm seal")
            }
        }
    }

    pub fn open(&mut self, ad: &[u8], ciphertext: &[u8]) -> Result<Vec<u8>, String> {
        match self.cipher.as_ref() {
            None => Ok(ciphertext.to_vec()),
            Some(cipher) => {
                let nonce = nonce_bytes(self.nonce);
                self.nonce += 1;
                cipher
                    .decrypt(
                        Nonce::from_slice(&nonce),
                        Payload {
                            msg: ciphertext,
                            aad: ad,
                        },
                    )
                    .map_err(|_| "noise: AEAD authentication failed".to_string())
            }
        }
    }
}

struct SymmetricState {
    ck: [u8; 32],
    h: [u8; 32],
    cipher: CipherState,
}

impl SymmetricState {
    fn new() -> Self {
        let mut initial = [0u8; HASHLEN];
        if PROTOCOL.len() <= HASHLEN {
            initial[..PROTOCOL.len()].copy_from_slice(PROTOCOL);
        } else {
            initial = sha256(PROTOCOL);
        }
        let mut state = Self {
            ck: initial,
            h: initial,
            cipher: CipherState::empty(),
        };
        state.mix_hash(b"");
        state
    }

    fn mix_hash(&mut self, data: &[u8]) {
        let mut buf = Vec::with_capacity(HASHLEN + data.len());
        buf.extend_from_slice(&self.h);
        buf.extend_from_slice(data);
        self.h = sha256(&buf);
    }

    fn mix_key(&mut self, ikm: &[u8]) {
        let out = hkdf(&self.ck, ikm, 2);
        self.ck = out[0];
        self.cipher = CipherState::with_key(&out[1]);
    }

    fn encrypt_and_hash(&mut self, plaintext: &[u8]) -> Vec<u8> {
        let ad = self.h;
        let ct = self.cipher.seal(&ad, plaintext);
        self.mix_hash(&ct);
        ct
    }

    fn decrypt_and_hash(&mut self, ciphertext: &[u8]) -> Result<Vec<u8>, String> {
        let ad = self.h;
        let pt = self.cipher.open(&ad, ciphertext)?;
        self.mix_hash(ciphertext);
        Ok(pt)
    }

    fn split(&mut self) -> (CipherState, CipherState) {
        let out = hkdf(&self.ck, b"", 2);
        (
            CipherState::with_key(&out[0]),
            CipherState::with_key(&out[1]),
        )
    }
}

pub struct Initiator {
    symmetric: SymmetricState,
    ephemeral: Option<StaticSecret>,
    remote_ephemeral: Option<[u8; 32]>,
    phase: u8,
}

impl Initiator {
    pub fn new() -> Self {
        Self {
            symmetric: SymmetricState::new(),
            ephemeral: None,
            remote_ephemeral: None,
            phase: 1,
        }
    }

    fn dh(secret: &StaticSecret, peer: &[u8; 32]) -> Result<[u8; 32], String> {
        let shared = secret.diffie_hellman(&PublicKey::from(*peer));
        if !shared.was_contributory() {
            return Err("noise: all-zero DH output".to_string());
        }
        Ok(*shared.as_bytes())
    }

    pub fn write_message1(&mut self) -> Vec<u8> {
        let secret = StaticSecret::from(rand::random::<[u8; 32]>());
        let public = PublicKey::from(&secret);
        let mut message = public.as_bytes().to_vec();
        self.symmetric.mix_hash(public.as_bytes());
        let payload = random_nonce_payload();
        message.extend_from_slice(&self.symmetric.encrypt_and_hash(&payload));
        self.ephemeral = Some(secret);
        self.phase = 2;
        message
    }

    pub fn read_message2(&mut self, message: &[u8]) -> Result<Vec<u8>, String> {
        if message.len() < 96 {
            return Err(format!(
                "noise: message2 too short ({} bytes)",
                message.len()
            ));
        }
        let secret = self
            .ephemeral
            .as_ref()
            .ok_or_else(|| "noise: missing ephemeral secret".to_string())?
            .clone();

        let mut remote = [0u8; 32];
        remote.copy_from_slice(&message[..32]);
        self.symmetric.mix_hash(&remote);
        self.symmetric.mix_key(&Self::dh(&secret, &remote)?);

        let static_key = self.symmetric.decrypt_and_hash(&message[32..80])?;
        let mut remote_static = [0u8; 32];
        if static_key.len() != 32 {
            return Err("noise: responder static key is not 32 bytes".to_string());
        }
        remote_static.copy_from_slice(&static_key);
        self.symmetric.mix_key(&Self::dh(&secret, &remote_static)?);

        let payload = self.symmetric.decrypt_and_hash(&message[80..])?;
        self.remote_ephemeral = Some(remote);
        self.phase = 3;
        Ok(payload)
    }

    pub fn write_message3(&mut self) -> Result<Vec<u8>, String> {
        let remote = self
            .remote_ephemeral
            .ok_or_else(|| "noise: missing responder ephemeral".to_string())?;
        let secret = StaticSecret::from(rand::random::<[u8; 32]>());
        let public = PublicKey::from(&secret);
        let mut message = self.symmetric.encrypt_and_hash(public.as_bytes());
        self.symmetric.mix_key(&Self::dh(&secret, &remote)?);
        message.extend_from_slice(&self.symmetric.encrypt_and_hash(b""));
        self.phase = 5;
        Ok(message)
    }

    pub fn split(&mut self) -> (CipherState, CipherState) {
        self.symmetric.split()
    }
}

fn random_nonce_payload() -> Vec<u8> {
    let nonce: [u8; 32] = rand::random();
    let mut payload = Vec::with_capacity(34);
    payload.push(0x0a);
    payload.push(0x20);
    payload.extend_from_slice(&nonce);
    payload
}
