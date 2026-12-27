use rostra_core::event::{EventContentRaw, EventKind, IrohNodeId, content_kind};
use rostra_core::id::RostraIdSecretKey;
use rostra_core::{Event, Timestamp};

use crate::BrowserIdentity;
use crate::protocol::{Discovery, SigningRequest, auth_message};

#[test]
fn maximum_existing_media_survives_browser_signing_without_wire_changes() {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../tests/fixtures/media-signature.json")).unwrap();
    let data_len = fixture["data_len"].as_u64().unwrap() as u32;
    let mut bytes = vec![0xa2, 0x61, b'm', 0x78, 24];
    bytes.extend_from_slice(b"application/octet-stream");
    bytes.extend_from_slice(&[0x61, b'd', 0x9a]);
    bytes.extend_from_slice(&data_len.to_be_bytes());
    bytes.extend(std::iter::repeat_n([0x18, 0xff], data_len as usize).flatten());
    let content = EventContentRaw::new(bytes);
    assert!(content.as_ref().len() <= crate::protocol::MAX_EVENT_CONTENT_BYTES);
    let event: Event = serde_json::from_value(fixture["event"].clone()).unwrap();
    assert_eq!(content.compute_content_hash(), event.content_hash);
    let signature = BrowserIdentity::from_entropy([7; 32])
        .sign(
            SigningRequest::Event { event, content },
            event.timestamp.as_u64(),
        )
        .unwrap();
    assert_eq!(
        serde_json::to_value(signature).unwrap(),
        fixture["signature"]
    );
    event.verify_signature(signature).unwrap();
}

#[test]
fn wrapping_restores_only_authenticated_session_and_account() {
    let identity = BrowserIdentity::from_entropy([7; 32]);
    let generation = "ab".repeat(32);
    let blob = identity.wrap([9; 32], generation.clone(), [3; 24]).unwrap();
    // Captured with chacha20poly1305 0.10.1 before the dependency migration.
    assert_eq!(
        blob.ciphertext,
        [
            153, 48, 207, 176, 109, 90, 112, 119, 238, 137, 181, 162, 123, 81, 164, 98, 243, 61,
            63, 67, 201, 18, 176, 190, 76, 152, 180, 70, 140, 9, 226, 25, 149, 215, 41, 91, 19,
            184, 105, 133, 39, 102, 113, 242, 238, 77, 133, 59,
        ]
    );
    // English recovery spelling captured with bip39 2.2.2.
    assert_eq!(
        identity.recovery_phrase(),
        "alpha deal scrub asthma idea logic bright thought alpha deal scrub asthma idea logic bright thought alpha deal scrub asthma idea logic bright truly"
    );
    let restored =
        BrowserIdentity::unwrap([9; 32], identity.id(), &generation, blob.clone()).unwrap();
    assert_eq!(restored.recovery_phrase(), identity.recovery_phrase());
    assert!(BrowserIdentity::unwrap([8; 32], identity.id(), &generation, blob.clone()).is_err());
    assert!(
        BrowserIdentity::unwrap([9; 32], identity.id(), &"ac".repeat(32), blob.clone()).is_err()
    );
    assert!(
        BrowserIdentity::unwrap(
            [9; 32],
            BrowserIdentity::from_entropy([8; 32]).id(),
            &generation,
            blob.clone()
        )
        .is_err()
    );
    let mut damaged = blob.clone();
    damaged.ciphertext[0] ^= 1;
    assert!(BrowserIdentity::unwrap([9; 32], identity.id(), &generation, damaged).is_err());
    let mut damaged = blob.clone();
    damaged.nonce[0] ^= 1;
    assert!(BrowserIdentity::unwrap([9; 32], identity.id(), &generation, damaged).is_err());
    let mut damaged = blob;
    damaged.version += 1;
    assert!(BrowserIdentity::unwrap([9; 32], identity.id(), &generation, damaged).is_err());
}

#[test]
fn contentless_head_merges_preserve_zero_hash_wire_format() {
    let root = RostraIdSecretKey::from_bytes([7; 32]);
    let mut identity = BrowserIdentity::from_entropy(root.to_bytes());
    let event = Event::builder_raw_content()
        .author(root.id())
        .kind(EventKind::NULL)
        .build();
    let signature = identity
        .sign(
            SigningRequest::Event {
                event,
                content: EventContentRaw::new(vec![]),
            },
            event.timestamp.as_u64(),
        )
        .unwrap();
    assert_eq!(signature, event.sign_by(root));
}

#[test]
fn recovery_and_public_signatures_preserve_existing_identity() {
    let root = RostraIdSecretKey::from_bytes([7; 32]);
    let mut browser = BrowserIdentity::import(&root.to_string()).unwrap();
    assert_eq!(browser.id(), root.id());
    assert_eq!(browser.recovery_phrase(), root.to_string());
    let (mut event, content) = Event::builder(&content_kind::SocialPost::new(
        "local browser".into(),
        None,
        Default::default(),
    ))
    .author(root.id())
    .build()
    .unwrap();
    event.timestamp = Timestamp::from(1_700_000_000).into();
    let signature = browser
        .sign(
            SigningRequest::Event {
                event,
                content: content.clone(),
            },
            1_700_000_000,
        )
        .unwrap();
    assert_eq!(signature, event.sign_by(root));
    event.verify_signature(signature).unwrap();

    let mut changed = event;
    changed.flags |= Event::PRIVATE_FLAG;
    let signature = browser
        .sign_event(changed, &content, 1_700_000_000)
        .expect("the replication hint does not change the signing intent");
    changed.verify_signature(signature).unwrap();
    changed.flags |= 1 << 7;
    assert!(
        browser
            .sign_event(changed, &content, 1_700_000_000)
            .is_err()
    );

    changed = event;
    changed.kind = EventKind::DIRECT_MESSAGE;
    assert!(
        browser
            .sign(
                SigningRequest::Event {
                    event: changed,
                    content: content.clone()
                },
                1_700_000_000
            )
            .is_err()
    );
    assert!(
        browser
            .sign(
                SigningRequest::Event {
                    event,
                    content: EventContentRaw::new(vec![])
                },
                1_700_000_000
            )
            .is_err()
    );
    changed = event;
    changed.author = RostraIdSecretKey::from_bytes([8; 32]).id();
    assert!(
        browser
            .sign(
                SigningRequest::Event {
                    event: changed,
                    content
                },
                1_700_000_000
            )
            .is_err()
    );
}

#[test]
fn auth_and_discovery_are_separate_from_events_and_bound_to_endpoint() {
    let root = RostraIdSecretKey::from_bytes([7; 32]);
    let mut browser = BrowserIdentity::from_entropy([7; 32]);
    let nonce = "01".repeat(32);
    let signature = browser
        .authenticate("https://rostra.example", &nonce)
        .unwrap();
    Event::verify_signature_raw(
        &auth_message(root.id(), "https://rostra.example", &nonce),
        signature,
        root.id(),
    )
    .unwrap();
    assert!(
        Event::verify_signature_raw(
            &auth_message(root.id(), "https://other.example", &nonce),
            signature,
            root.id()
        )
        .is_err()
    );
    let endpoint = IrohNodeId::from_bytes([9; 32]);
    let proposal = Discovery {
        id: root.id(),
        endpoint,
        head: None,
        timestamp: 1_700_000_000_000_000,
    };
    assert!(
        browser
            .sign(SigningRequest::Discovery(proposal.clone()), 1_700_000_000)
            .is_err()
    );
    browser.set_endpoint(endpoint);
    let signature = browser
        .sign(SigningRequest::Discovery(proposal.clone()), 1_700_000_000)
        .unwrap();
    Event::verify_signature_raw(&proposal.signable().unwrap(), signature, root.id()).unwrap();
    assert!(
        browser
            .sign(SigningRequest::Discovery(proposal), 1_700_000_000)
            .is_err()
    );
}
