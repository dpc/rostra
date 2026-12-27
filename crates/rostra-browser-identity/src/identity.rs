use ed25519_dalek::{Signer as _, SigningKey};
use rostra_core::event::{
    Event, EventContentKind, EventKind, EventSignature, IrohNodeId, content_kind,
};
use rostra_core::id::{RostraId, RostraIdSecretKey};
use zeroize::Zeroizing;

use crate::protocol::{SigningRequest, auth_message};

/// A root held only in Rust memory for the lifetime of the signer document.
///
/// Export is explicit for recovery. Temporary compiler/runtime copies cannot
/// be promised erased; zeroization is best effort, not forensic protection.
pub struct BrowserIdentity {
    /// Entropy, not BIP39's password-derived seed.
    pub(crate) entropy: Zeroizing<[u8; 32]>,
    /// The server's independent transport key approved during sign-in.
    endpoint: Option<IrohNodeId>,
    /// Last discovery sequence signed by this document.
    discovery_timestamp: u64,
}

impl BrowserIdentity {
    /// Import the existing 24-word Rostra credential locally.
    pub fn import(phrase: &str) -> Result<Self, String> {
        let secret: RostraIdSecretKey = phrase.parse().map_err(|_| "Invalid recovery phrase")?;
        Ok(Self::from_entropy(secret.to_bytes()))
    }

    /// Create an identity from 32 bytes supplied by the browser's secure RNG.
    pub fn from_entropy(entropy: [u8; 32]) -> Self {
        Self {
            entropy: Zeroizing::new(entropy),
            endpoint: None,
            discovery_timestamp: 0,
        }
    }

    fn secret(&self) -> RostraIdSecretKey {
        RostraIdSecretKey::from_bytes(*self.entropy)
    }

    /// Return the public identity without exporting its root.
    pub fn id(&self) -> RostraId {
        self.secret().id()
    }

    /// Export the local recovery phrase only on explicit recovery/create
    /// action.
    pub fn recovery_phrase(&self) -> String {
        self.secret().to_string()
    }

    /// Approve this server's separate transport identity for this document.
    pub fn set_endpoint(&mut self, endpoint: IrohNodeId) {
        self.endpoint = Some(endpoint);
    }

    /// Sign a domain-separated, origin-bound authentication challenge.
    pub fn authenticate(&self, origin: &str, nonce: &str) -> Result<EventSignature, String> {
        if nonce.len() != 64 || !nonce.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err("Invalid authentication challenge".into());
        }
        Ok(SigningKey::from(self.secret())
            .sign(&auth_message(self.id(), origin, nonce))
            .into())
    }

    /// Check a typed public proposal and sign it, never a DM or arbitrary
    /// bytes.
    pub fn sign(
        &mut self,
        request: SigningRequest,
        now_seconds: u64,
    ) -> Result<EventSignature, String> {
        match request {
            SigningRequest::Event { event, content } => {
                self.sign_event(event, &content, now_seconds)
            }
            SigningRequest::Discovery(proposal) => {
                if proposal.id != self.id()
                    || Some(proposal.endpoint) != self.endpoint
                    || proposal
                        .timestamp
                        .abs_diff(now_seconds.saturating_mul(1_000_000))
                        > 300_000_000
                    || proposal.timestamp <= self.discovery_timestamp
                {
                    return Err("Unsupported discovery proposal".into());
                }
                let signature = SigningKey::from(self.secret())
                    .sign(&proposal.signable()?)
                    .into();
                self.discovery_timestamp = proposal.timestamp;
                Ok(signature)
            }
        }
    }

    /// Validate and sign borrowed encoded content without copying its owner.
    pub fn sign_event(
        &self,
        event: Event,
        content: &rostra_core::event::EventContentUnsized,
        now_seconds: u64,
    ) -> Result<EventSignature, String> {
        let supported_flags =
            Event::DELETE_PARENT_AUX_CONTENT_FLAG | Event::SINGLETON_FLAG | Event::PRIVATE_FLAG;
        if event.author != self.id()
            || event.version != 0
            || event.flags & !supported_flags != 0
            || u32::from(event.content_len) as usize != content.as_ref().len()
            || content.as_ref().len() > crate::protocol::MAX_EVENT_CONTENT_BYTES
            || event.timestamp.as_u64().abs_diff(now_seconds) > 300
        {
            return Err("Unsupported event proposal".into());
        }
        match event.kind {
            EventKind::NULL if content.as_ref().is_empty() && event.flags == 0 => {}
            EventKind::SOCIAL_POST => validate::<content_kind::SocialPost>(content)?,
            EventKind::SOCIAL_VOTE => validate::<content_kind::SocialVote>(content)?,
            EventKind::SOCIAL_PROFILE_UPDATE => {
                validate::<content_kind::SocialProfileUpdate>(content)?
            }
            EventKind::SOCIAL_MEDIA => {
                content_kind::SocialMedia::validate_encoded(content.as_ref())
                    .map_err(|_| "Invalid public media intent")?
            }
            EventKind::SHOUTBOX => validate::<content_kind::Shoutbox>(content)?,
            EventKind::FOLLOW | EventKind::UNFOLLOW => validate::<content_kind::Follow>(content)?,
            EventKind::NODE_ANNOUNCEMENT => {
                let announcement = content
                    .deserialize_cbor::<content_kind::NodeAnnouncement>()
                    .map_err(|_| "Invalid endpoint announcement")?;
                let content_kind::NodeAnnouncement::Iroh { addr } = announcement;
                if Some(addr) != self.endpoint {
                    return Err("Unapproved transport endpoint".into());
                }
            }
            _ => return Err("Unsupported signing intent".into()),
        }
        let contentless_merge = event.kind == EventKind::NULL
            && content.as_ref().is_empty()
            && event.content_hash == rostra_core::ContentHash::ZERO;
        if !contentless_merge && content.compute_content_hash() != event.content_hash {
            return Err("Content hash mismatch".into());
        }
        Ok(event.sign_by(self.secret()))
    }
}

fn validate<T: EventContentKind>(
    content: &rostra_core::event::EventContentUnsized,
) -> Result<(), String> {
    content
        .deserialize_cbor::<T>()
        .map_err(|_| "Invalid public content")?
        .validate()
        .map_err(|_| "Invalid public intent".into())
}
