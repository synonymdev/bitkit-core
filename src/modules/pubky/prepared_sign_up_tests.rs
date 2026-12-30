//! Tests for the look ahead of a sign-up, through the exported calls, against
//! the stand-ins of the first profile save's tests.

use std::sync::Arc;
use std::time::Duration;

use pubky::pkarr::{self, dns::rdata::SVCB, SignedPacket};
use tokio::sync::Semaphore;
use tokio::time::sleep;

use super::client::prepared_sign_up;
use super::identity_tests::CLIENT_CONFIG;
use super::new_profile_tests::World;
use super::read_limit_tests::default_client;
use super::PubkyError;
use crate::{
    pubky_discard_prepared_grant_sign_up, pubky_prepare_grant_sign_up, pubky_revoke_grant_session,
};

const CACHE: &str = "policy=CacheOnly";
const NETWORK: &str = "policy=NetworkOnly";
const SIGN_UP: &str = "POST /auth/grant/signup";

/// The looks at records since the last call of this.
fn looks(world: &World) -> Vec<String> {
    std::mem::take(&mut world.state.lock().unwrap().looks)
}

fn key(world: &World) -> String {
    world.user.public_key().z32()
}

/// What a sign-up without a look ahead asks the relays. It starts with Core's
/// look into the caches and the network.
async fn plain_sign_up() -> Vec<String> {
    let world = World::start().await;
    world.sign_up().await.unwrap();
    let looks = looks(&world);
    assert_eq!(looks[..2], [CACHE, NETWORK], "{looks:?}");
    looks
}

/// [`plain_sign_up`] without the look in the network.
fn short(plain: &[String]) -> Vec<String> {
    [&plain[..1], &plain[2..]].concat()
}

async fn look_ahead(world: &World) {
    assert!(pubky_prepare_grant_sign_up(key(world)).await.unwrap());
    assert_eq!(looks(world), [CACHE, NETWORK]);
}

/// Sign up and return what that asked the relays.
async fn signed_up(world: &World) -> Vec<String> {
    world.sign_up().await.unwrap();
    assert!(world.requests().contains(&SIGN_UP.to_string()));
    looks(world)
}

/// Another holder of the identity's keys names `homeserver` in its record.
fn record_names(world: &World, homeserver: &str) {
    let keypair = pkarr::Keypair::from_secret_key(&world.user.secret());
    let record = SignedPacket::builder()
        .https(
            "_pubky".try_into().unwrap(),
            SVCB::new(1, homeserver.try_into().unwrap()),
            3600,
        )
        .sign(&keypair)
        .unwrap();
    let mut state = world.state.lock().unwrap();
    state.records.insert(
        format!("/{}", key(world)),
        record.to_relay_payload().to_vec(),
    );
}

#[tokio::test]
async fn a_sign_up_after_a_look_ahead_looks_into_the_caches_only() {
    let _client = CLIENT_CONFIG.lock().await;
    let plain = plain_sign_up().await;
    let world = World::start().await;
    look_ahead(&world).await;

    assert_eq!(signed_up(&world).await, short(&plain));
    default_client().await;
}

#[tokio::test]
async fn a_look_ahead_serves_one_sign_up() {
    let _client = CLIENT_CONFIG.lock().await;
    let plain = plain_sign_up().await;
    let world = World::start().await;
    look_ahead(&world).await;
    world.refuse(SIGN_UP);
    world.sign_up().await.unwrap_err();
    world.requests();
    looks(&world);

    assert_eq!(signed_up(&world).await, plain);
    default_client().await;
}

#[tokio::test]
async fn a_look_ahead_counts_for_a_minute() {
    let _client = CLIENT_CONFIG.lock().await;
    let plain = plain_sign_up().await;
    for (age, expected) in [(59, short(&plain)), (60, plain.clone())] {
        let world = World::start().await;
        look_ahead(&world).await;
        prepared_sign_up().unwrap().age(Duration::from_secs(age));

        assert_eq!(signed_up(&world).await, expected, "{age} seconds");
    }
    default_client().await;
}

#[tokio::test]
async fn a_look_ahead_of_another_identity_does_not_count() {
    let _client = CLIENT_CONFIG.lock().await;
    let plain = plain_sign_up().await;
    let other = pubky::Keypair::random().public_key().z32();
    for own_first in [false, true] {
        let world = World::start().await;
        if own_first {
            look_ahead(&world).await;
        }
        pubky_prepare_grant_sign_up(other.clone()).await.unwrap();
        looks(&world);

        assert_eq!(signed_up(&world).await, plain);
    }
    default_client().await;
}

#[tokio::test]
async fn a_failed_look_ahead_does_not_count() {
    let _client = CLIENT_CONFIG.lock().await;
    let plain = plain_sign_up().await;
    let world = World::start().await;
    look_ahead(&world).await;
    world.state.lock().unwrap().failing_looks = true;
    let failed = pubky_prepare_grant_sign_up(key(&world)).await;
    assert!(
        matches!(failed, Err(PubkyError::Transport { .. })),
        "{failed:?}"
    );
    world.state.lock().unwrap().failing_looks = false;
    looks(&world);

    assert_eq!(signed_up(&world).await, plain);
    default_client().await;
}

#[tokio::test]
async fn a_sign_up_waits_for_a_look_ahead_that_still_runs() {
    let _client = CLIENT_CONFIG.lock().await;
    let plain = plain_sign_up().await;
    let held = Arc::new(Semaphore::new(0));
    let world = World::start().await;
    world.state.lock().unwrap().held_looks = Some(held.clone());

    let (looked, signed_up, ()) = tokio::join!(
        pubky_prepare_grant_sign_up(key(&world)),
        async {
            sleep(Duration::from_millis(100)).await;
            world.sign_up().await
        },
        async {
            sleep(Duration::from_millis(400)).await;
            held.add_permits(100);
        },
    );

    assert!(looked.unwrap());
    signed_up.unwrap();
    let mut expected = vec![CACHE.to_string(), NETWORK.to_string()];
    expected.extend(short(&plain));
    assert_eq!(looks(&world), expected);
    default_client().await;
}

#[tokio::test]
async fn a_record_that_reached_the_caches_after_the_look_ahead_is_kept() {
    let _client = CLIENT_CONFIG.lock().await;
    let world = World::start().await;
    look_ahead(&world).await;
    record_names(&world, &pubky::Keypair::random().public_key().z32());

    let refused = world.sign_up().await;

    assert!(
        matches!(refused, Err(PubkyError::Refused { .. })),
        "{refused:?}"
    );
    assert_eq!(world.requests(), Vec::<String>::new());
    default_client().await;
}

#[tokio::test]
async fn a_look_ahead_says_when_there_is_a_record() {
    let _client = CLIENT_CONFIG.lock().await;
    let world = World::start().await;
    record_names(&world, &world.homeserver.z32());

    assert!(!pubky_prepare_grant_sign_up(key(&world)).await.unwrap());
    default_client().await;
}

#[tokio::test]
async fn a_client_change_a_sign_out_or_leaving_drops_the_look_ahead() {
    let _client = CLIENT_CONFIG.lock().await;
    let plain = plain_sign_up().await;
    for end in ["client change", "sign-out", "leaving"] {
        let world = World::start().await;
        look_ahead(&world).await;
        match end {
            "client change" => world.change_client(),
            // Also one that fails, here for a secret that restores nothing.
            "sign-out" => {
                pubky_revoke_grant_session("no session".into(), "bitkit.to".into())
                    .await
                    .unwrap_err();
            }
            _ => pubky_discard_prepared_grant_sign_up().unwrap(),
        }

        assert_eq!(signed_up(&world).await, plain, "{end}");
    }
    default_client().await;
}

#[tokio::test]
async fn the_minute_begins_when_the_look_ahead_answers() {
    let _client = CLIENT_CONFIG.lock().await;
    let plain = plain_sign_up().await;
    let held = Arc::new(Semaphore::new(0));
    let world = World::start().await;
    world.state.lock().unwrap().held_looks = Some(held.clone());

    let (looked, ()) = tokio::join!(pubky_prepare_grant_sign_up(key(&world)), async {
        sleep(Duration::from_secs(2)).await;
        held.add_permits(100);
    });
    assert!(looked.unwrap());
    looks(&world);
    // Older than a minute if counted from the look's start, not from its answer.
    prepared_sign_up().unwrap().age(Duration::from_secs(59));

    assert_eq!(signed_up(&world).await, short(&plain));
    default_client().await;
}

#[tokio::test]
async fn a_look_ahead_left_while_it_runs_keeps_nothing() {
    let _client = CLIENT_CONFIG.lock().await;
    let plain = plain_sign_up().await;
    let held = Arc::new(Semaphore::new(0));
    let world = World::start().await;
    world.state.lock().unwrap().held_looks = Some(held.clone());

    let (looked, ()) = tokio::join!(pubky_prepare_grant_sign_up(key(&world)), async {
        sleep(Duration::from_millis(100)).await;
        pubky_discard_prepared_grant_sign_up().unwrap();
        held.add_permits(100);
    });

    looked.unwrap();
    looks(&world);
    assert_eq!(signed_up(&world).await, plain);
    default_client().await;
}
