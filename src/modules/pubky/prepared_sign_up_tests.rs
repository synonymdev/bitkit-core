//! Tests for the look ahead of a sign-up, through the exported calls, against
//! the stand-ins of the first profile save's tests.

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use pubky::pkarr::{self, dns::rdata::SVCB, SignedPacket};
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

use super::client::sign_up_client;
use super::identity_tests::CLIENT_CONFIG;
use super::new_profile_tests::World;
use super::prepared_sign_up::PreparedSignUp;
use super::read_limit_tests::default_client;
use super::PubkyError;
use crate::{
    pubky_app_profile_session_capabilities, pubky_discard_prepared_grant_sign_up,
    pubky_grant_sign_up, pubky_prepare_grant_sign_up, pubky_revoke_grant_session,
    wipe_all_databases,
};

const CACHE: &str = "policy=CacheOnly";
const NETWORK: &str = "policy=NetworkOnly";
const SIGN_UP: &str = "POST /auth/grant/signup";

/// What the shared client keeps of a look ahead.
fn kept() -> Arc<PreparedSignUp> {
    sign_up_client().unwrap().prepared_sign_up
}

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
    let record = record_of(&world.user, homeserver);
    let mut state = world.state.lock().unwrap();
    state.records.insert(format!("/{}", key(world)), record);
}

/// The record of `user` that names `homeserver`, as a relay answers with it.
fn record_of(user: &pubky::Keypair, homeserver: &str) -> Vec<u8> {
    let keypair = pkarr::Keypair::from_secret_key(&user.secret());
    let record = SignedPacket::builder()
        .https(
            "_pubky".try_into().unwrap(),
            SVCB::new(1, homeserver.try_into().unwrap()),
            3600,
        )
        .sign(&keypair)
        .unwrap();
    record.to_relay_payload().to_vec()
}

/// The identity has a record, but none of its entries names a homeserver.
fn names_no_homeserver(world: &World) {
    let keypair = pkarr::Keypair::from_secret_key(&world.user.secret());
    let record = SignedPacket::builder()
        .address(
            "note".try_into().unwrap(),
            std::net::Ipv4Addr::LOCALHOST.into(),
            3600,
        )
        .sign(&keypair)
        .unwrap()
        .to_relay_payload()
        .to_vec();
    let mut state = world.state.lock().unwrap();
    state.records.insert(format!("/{}", key(world)), record);
}

/// Hold the looks that the relays take from here on, until `held` has permits.
fn hold_looks(world: &World, held: &Arc<Semaphore>) {
    world.state.lock().unwrap().held_looks = Some(held.clone());
}

/// Wait until a relay holds the look of `looked`, and let the later ones pass.
/// Fails when that ends first or never asks a relay: the tests that wait for
/// [`CLIENT_CONFIG`] would hang with this one.
async fn a_look_hangs(world: &World, looked: &mut JoinHandle<Result<bool, PubkyError>>) {
    let asked = async {
        while world.state.lock().unwrap().relayed == 0 {
            sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::select! {
        // First, as a look that asked may have ended by now.
        biased;
        asked = timeout(Duration::from_secs(10), asked) => {
            asked.expect("the look asks no relay")
        }
        ended = looked => panic!("the look ended before it asked a relay: {ended:?}"),
    }
    world.state.lock().unwrap().held_looks = None;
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
    for (age, expected) in [(50, short(&plain)), (60, plain.clone())] {
        let world = World::start().await;
        look_ahead(&world).await;
        let age = Duration::from_secs(age);
        kept().change_answer_times(|at, wall| {
            *at -= age;
            *wall -= age;
        });

        assert_eq!(signed_up(&world).await, expected, "{age:?}");
    }
    default_client().await;
}

#[tokio::test]
async fn a_look_ahead_is_old_when_either_clock_says_so() {
    let _client = CLIENT_CONFIG.lock().await;
    let plain = plain_sign_up().await;
    let age = Duration::from_secs(60);
    for case in [
        "old by the wall clock",
        "wall clock set back",
        "old by the monotonic clock",
    ] {
        let world = World::start().await;
        look_ahead(&world).await;
        kept().change_answer_times(|at, wall| match case {
            // As after sleep, in which the monotonic clock stands still.
            "old by the wall clock" => *wall -= age,
            // The answer now comes after the present.
            "wall clock set back" => *wall += age,
            _ => *at -= age,
        });

        assert_eq!(signed_up(&world).await, plain, "{case}");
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
async fn a_call_refused_for_its_input_drops_an_earlier_look_ahead() {
    let _client = CLIENT_CONFIG.lock().await;
    let plain = plain_sign_up().await;
    for refused in ["look ahead", "sign-up", "sign-out"] {
        let world = World::start().await;
        look_ahead(&world).await;
        match refused {
            "look ahead" => {
                let malformed = pubky_prepare_grant_sign_up("no key".into()).await;
                malformed.unwrap_err();
            }
            "sign-up" => {
                let sign_up = pubky_grant_sign_up(
                    hex::encode(world.user.secret()),
                    "no key".into(),
                    None,
                    "bitkit.to".into(),
                    pubky_app_profile_session_capabilities(),
                );
                sign_up.await.unwrap_err();
            }
            _ => {
                let sign_out = pubky_revoke_grant_session("no session".into(), String::new());
                sign_out.await.unwrap_err();
            }
        }

        assert_eq!(signed_up(&world).await, plain, "{refused}");
    }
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
async fn a_record_that_names_no_homeserver_counts_as_none_and_the_sign_up_still_checks() {
    let _client = CLIENT_CONFIG.lock().await;
    let world = World::start().await;
    names_no_homeserver(&world);
    assert!(pubky_prepare_grant_sign_up(key(&world)).await.unwrap());
    assert_eq!(looks(&world), [CACHE, NETWORK]);
    signed_up(&world).await;

    let world = World::start().await;
    names_no_homeserver(&world);
    assert!(pubky_prepare_grant_sign_up(key(&world)).await.unwrap());
    // A move that only the network has by now. The caches hold the record, so
    // the sign-up looks in the network again and sees it.
    let moved = record_of(&world.user, &pubky::Keypair::random().public_key().z32());
    world.state.lock().unwrap().network_looks = Some((200, moved));

    let refused = world.sign_up().await;

    assert!(
        matches!(refused, Err(PubkyError::Refused { .. })),
        "{refused:?}"
    );
    assert_eq!(world.requests(), Vec::<String>::new());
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

/// The runtime may start on a look only after the user left. The exported call
/// makes the future and then hands it to the runtime, so this holds it back.
#[tokio::test]
async fn a_look_ahead_that_waits_for_the_runtime_ends_as_one_that_runs() {
    let _client = CLIENT_CONFIG.lock().await;
    let plain = plain_sign_up().await;
    for end in ["client change", "sign-out", "leaving"] {
        let world = World::start().await;
        let queued = super::pubky_prepare_grant_sign_up(key(&world));
        match end {
            "client change" => world.change_client(),
            "sign-out" => {
                pubky_revoke_grant_session("no session".into(), "bitkit.to".into())
                    .await
                    .unwrap_err();
            }
            _ => pubky_discard_prepared_grant_sign_up().unwrap(),
        }
        assert!(queued.await.unwrap());
        looks(&world);

        assert_eq!(signed_up(&world).await, plain, "{end}");
    }
    default_client().await;
}

/// The runtime may start on a sign-out only after the next sign-up or look
/// ahead. The exported calls make their futures and then hand them to the
/// runtime, so this holds them back.
#[tokio::test]
async fn a_sign_out_that_waits_for_the_runtime_drops_only_an_earlier_look_ahead() {
    let _client = CLIENT_CONFIG.lock().await;
    let sign_out = || super::pubky_revoke_grant_session("no session".into(), "bitkit.to".into());

    let world = World::start().await;
    look_ahead(&world).await;
    let queued = sign_out();
    let sign_up = super::pubky_grant_sign_up(
        hex::encode(world.user.secret()),
        world.homeserver.z32(),
        None,
        "bitkit.to".into(),
        pubky_app_profile_session_capabilities(),
    );
    queued.await.unwrap_err();
    // Only the network has this one, so a look into the caches misses it.
    let moved = record_of(&world.user, &pubky::Keypair::random().public_key().z32());
    world.state.lock().unwrap().network_looks = Some((200, moved));

    let refused = sign_up.await;

    assert!(
        matches!(refused, Err(PubkyError::Refused { .. })),
        "{refused:?}"
    );
    assert!(!world.requests().contains(&SIGN_UP.to_string()));

    let plain = plain_sign_up().await;
    let world = World::start().await;
    let queued = sign_out();
    look_ahead(&world).await;
    queued.await.unwrap_err();

    assert_eq!(signed_up(&world).await, short(&plain));
    default_client().await;
}

#[tokio::test]
async fn the_minute_begins_when_the_look_ahead_answers() {
    let _client = CLIENT_CONFIG.lock().await;
    let plain = plain_sign_up().await;
    let held = Arc::new(Semaphore::new(0));
    let world = World::start().await;
    world.state.lock().unwrap().held_looks = Some(held.clone());

    let (looked, released) = tokio::join!(pubky_prepare_grant_sign_up(key(&world)), async {
        sleep(Duration::from_millis(100)).await;
        let released = (Instant::now(), SystemTime::now());
        held.add_permits(100);
        released
    });
    assert!(looked.unwrap());
    looks(&world);
    let mut counted_from = None;
    kept().change_answer_times(|at, wall| counted_from = Some((*at, *wall)));
    let (at, wall) = counted_from.unwrap();
    assert!(at >= released.0 && wall >= released.1);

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

#[tokio::test]
async fn a_sign_up_does_not_wait_for_a_look_ahead_that_nobody_wants() {
    let _client = CLIENT_CONFIG.lock().await;
    let other = pubky::Keypair::random().public_key().z32();
    for end in ["left", "dropped", "another identity"] {
        let held = Arc::new(Semaphore::new(0));
        let world = World::start().await;
        hold_looks(&world, &held);
        let looked_at = match end {
            "another identity" => other.clone(),
            _ => key(&world),
        };
        let mut looked = tokio::spawn(pubky_prepare_grant_sign_up(looked_at));
        a_look_hangs(&world, &mut looked).await;
        match end {
            "left" => pubky_discard_prepared_grant_sign_up().unwrap(),
            "dropped" => looked.abort(),
            _ => {}
        }

        timeout(Duration::from_secs(10), world.sign_up())
            .await
            .unwrap_or_else(|_| panic!("{end}: the sign-up waits for the look"))
            .unwrap();
        held.add_permits(100);
        let _ = looked.await;
    }
    default_client().await;
}

/// A sign-up that waits for its look, or that the runtime has not got to, when
/// the user leaves and the next form looks ahead. It resumes only after that.
#[tokio::test]
async fn a_sign_up_leaves_the_answer_to_the_next_form() {
    let key = || pubky::Keypair::random().public_key();
    let own = key();
    for (next, waits) in [
        (own.clone(), true),
        (own.clone(), false),
        (key(), true),
        (key(), false),
    ] {
        let prepared = Arc::new(PreparedSignUp::default());
        let mut look = Box::pin(prepared.look(&own, std::future::pending::<Result<_, ()>>()));
        timeout(Duration::ZERO, &mut look).await.unwrap_err();
        let mut sign_up = Box::pin(prepared.take(&own));
        if waits {
            timeout(Duration::ZERO, &mut sign_up).await.unwrap_err();
        }
        prepared.discard();
        let found = std::future::ready(Ok::<_, ()>(true));
        assert!(prepared.look(&next, found).await.unwrap());

        assert!(!sign_up.await);
        assert!(prepared.take(&next).await);
    }
}

#[tokio::test]
async fn a_sign_up_goes_on_with_the_client_whose_look_it_takes() {
    let _client = CLIENT_CONFIG.lock().await;
    let held = Arc::new(Semaphore::new(0));
    let world = World::start().await;
    hold_looks(&world, &held);
    // So that nothing follows its look into the caches.
    world.refuse(SIGN_UP);

    let (looked, refused, ()) = tokio::join!(
        pubky_prepare_grant_sign_up(key(&world)),
        async {
            sleep(Duration::from_millis(100)).await;
            world.sign_up().await
        },
        async {
            sleep(Duration::from_millis(400)).await;
            // Another client from here on, whose network has a record.
            let next = World::start().await;
            let record = record_of(&world.user, &next.homeserver.z32());
            next.state.lock().unwrap().network_looks = Some((200, record));
            held.add_permits(100);
        },
    );

    assert!(looked.unwrap());
    refused.unwrap_err();
    assert_eq!(world.requests(), [SIGN_UP]);
    // The caches of the look's client, not those of the new one.
    assert_eq!(looks(&world), [CACHE, NETWORK, CACHE]);
    default_client().await;
}

#[tokio::test]
async fn a_network_that_does_not_answer_keeps_nothing() {
    let _client = CLIENT_CONFIG.lock().await;
    let plain = plain_sign_up().await;
    let world = World::start().await;
    world.state.lock().unwrap().network_looks = Some((500, Vec::new()));

    let failed = pubky_prepare_grant_sign_up(key(&world)).await;

    assert!(
        matches!(failed, Err(PubkyError::Transport { .. })),
        "{failed:?}"
    );
    world.state.lock().unwrap().network_looks = None;
    looks(&world);
    assert_eq!(signed_up(&world).await, plain);
    default_client().await;
}

#[tokio::test]
async fn a_record_only_the_network_has_counts_and_drops_an_earlier_answer() {
    let _client = CLIENT_CONFIG.lock().await;
    let world = World::start().await;
    look_ahead(&world).await;
    let record = record_of(&world.user, &world.homeserver.z32());
    world.state.lock().unwrap().network_looks = Some((200, record));

    assert!(!pubky_prepare_grant_sign_up(key(&world)).await.unwrap());

    assert!(!kept().take(&world.user.public_key()).await);
    default_client().await;
}

#[tokio::test]
#[serial_test::serial(pubky_swaps_store)]
async fn a_wipe_drops_the_look_ahead() {
    let _client = CLIENT_CONFIG.lock().await;
    let plain = plain_sign_up().await;
    let world = World::start().await;
    look_ahead(&world).await;

    // Also one that fails, here when no database is set up.
    let _ = wipe_all_databases().await;

    assert_eq!(signed_up(&world).await, plain);
    default_client().await;
}
