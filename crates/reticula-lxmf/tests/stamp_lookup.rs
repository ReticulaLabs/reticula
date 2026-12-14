//! A peer that requires stamps must never be sent an unstamped message, even
//! when we have never heard it announce.
//!
//! The device hit this because a peer's requirements are learned from announces,
//! and a peer's *periodic* re-announce produces no event at all once the path is
//! known (the transport only emits one when the path improves). So a send may
//! have no record of what the peer wants. Rather than guess, `send` asks: a path
//! request is answered with a path response, which carries the same app data.
//!
//! These tests use real transports over real sockets, because the thing being
//! verified is the wire path, not a mock of it.

use std::net::UdpSocket;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rand_core::UnwrapErr;
use reticulum_sdk::destination::DestinationName;
use reticulum_sdk::hash::AddressHash;
use reticulum_sdk::identity::PrivateIdentity;
use reticulum_sdk::iface::udp::UdpInterface;
use reticulum_sdk::transport::{Transport, TransportConfig};

use reticula_lxmf::{LxmfClient, MessageStore};

/// Reserve `count` distinct free UDP ports and release them again.
///
/// Binding `127.0.0.1:0` inside the SDK would avoid collisions entirely, but
/// `UdpInterface` exposes no accessor for the address it ended up on, so the
/// port has to be known up front to be used as the other side's forward
/// address. There is a narrow window between releasing the port here and the
/// SDK binding it; the ports are picked from the ephemeral range to keep the
/// odds of anything else taking one negligible.
fn free_ports(count: usize) -> Vec<u16> {
    let mut sockets = Vec::new();
    let mut ports = Vec::new();
    while ports.len() < count {
        let s = UdpSocket::bind("127.0.0.1:0").expect("bind ephemeral port");
        ports.push(s.local_addr().expect("local addr").port());
        sockets.push(s);
    }
    drop(sockets);
    ports
}

fn ident() -> PrivateIdentity {
    PrivateIdentity::new_from_rand(&mut UnwrapErr(getrandom::SysRng))
}

async fn transport_on(bind: u16, forward: u16) -> Transport {
    let tp = Transport::new(TransportConfig::default());
    tp.iface_manager().lock().await.spawn(
        UdpInterface::new(
            format!("127.0.0.1:{bind}"),
            Some(format!("127.0.0.1:{forward}")),
        ),
        UdpInterface::spawn,
    );
    tp
}

/// msgpack announce app data as a reference client emits it:
/// `[display_name, stamp_cost, [supported_functionality]]`.
fn announce_app_data(name: &str, cost: Option<u8>) -> Vec<u8> {
    let list = match cost {
        Some(c) => vec![
            rmpv::Value::Binary(name.as_bytes().to_vec()),
            rmpv::Value::Integer(u64::from(c).into()),
            rmpv::Value::Array(vec![rmpv::Value::Integer(0.into())]),
        ],
        None => vec![
            rmpv::Value::Binary(name.as_bytes().to_vec()),
            rmpv::Value::Nil,
            rmpv::Value::Array(vec![rmpv::Value::Integer(0.into())]),
        ],
    };
    rmp_serde::to_vec(&list).expect("msgpack")
}

/// Our end of the conversation, plus a handle on the store to inspect it.
struct Us {
    client: Arc<LxmfClient>,
    store: Arc<std::sync::Mutex<MessageStore>>,
}

impl Us {
    async fn connect(mut transport: Transport, identity: PrivateIdentity) -> Self {
        let delivery = transport
            .add_destination(identity.clone(), DestinationName::new("lxmf", "delivery"))
            .await;
        let transport = Arc::new(transport);
        let store = Arc::new(std::sync::Mutex::new(MessageStore::new(64)));
        let client = Arc::new(LxmfClient::new(
            transport,
            identity,
            delivery,
            "reticula",
            store.clone(),
            256,
        ));
        tokio::spawn({
            let c = client.clone();
            async move {
                let _ = c.run().await;
            }
        });
        tokio::spawn({
            let c = client.clone();
            async move {
                let _ = c.run_discovery().await;
            }
        });
        Self { client, store }
    }

    /// The single outbound message we have stored.
    fn only_outbound(&self) -> (Option<[u8; 32]>, bool) {
        let guard = self.store.lock().unwrap();
        let m = guard
            .all()
            .iter()
            .find(|m| !m.incoming)
            .expect("an outbound message was stored");
        (m.stamp, m.stamp.is_some())
    }
}

/// The peer never announces on its own, so we only ever learn about it by
/// asking — which is the situation this whole mechanism exists to handle.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_send_to_a_peer_we_never_heard_announce_is_stamped() {
    let ports = free_ports(2);
    let (peer_port, our_port) = (ports[0], ports[1]);

    let peer_id = ident();
    let mut peer_tp = transport_on(peer_port, our_port).await;
    let peer_dest = peer_tp
        .add_destination(peer_id.clone(), DestinationName::new("lxmf", "delivery"))
        .await;
    // Require cost-8 stamps, published only as the destination's default so it
    // rides on the path response and not on any announce we might overhear.
    peer_dest
        .lock()
        .await
        .set_default_app_data(Some(announce_app_data("Stampy", Some(8))));
    let peer_addr = peer_dest.lock().await.desc.address_hash;
    // Held for the rest of the test but otherwise unused: the peer deliberately
    // never announces and is given no path, so it can only be discovered by
    // being asked. (Dropping the transport would cancel it.)
    let _peer_tp = peer_tp;

    let our_tp = transport_on(our_port, peer_port).await;
    let us = Us::connect(our_tp, ident()).await;
    tokio::time::sleep(Duration::from_millis(300)).await;

    assert!(
        !us.client.has_announced(peer_addr).await,
        "precondition: nothing has been announced to us"
    );

    let result = us
        .client
        .send(peer_addr.as_slice().try_into().unwrap(), "", "hello")
        .await;

    assert_eq!(
        us.client.stamp_cost(peer_addr).await,
        Some(8),
        "the send must have discovered what the peer requires"
    );
    assert!(result.is_ok(), "send failed: {result:?}");
    let (_, stamped) = us.only_outbound();
    assert!(
        stamped,
        "the message must carry a stamp, not go out unstamped"
    );
}

/// A peer that has told us it wants no stamps has answered the question. Asking
/// it again on every message would add the lookup delay to all of them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_peer_that_announced_no_stamps_is_recorded_as_heard() {
    let ports = free_ports(2);
    let (peer_port, our_port) = (ports[0], ports[1]);

    let peer_id = ident();
    let mut peer_tp = transport_on(peer_port, our_port).await;
    let peer_dest = peer_tp
        .add_destination(peer_id.clone(), DestinationName::new("lxmf", "delivery"))
        .await;
    peer_dest
        .lock()
        .await
        .set_default_app_data(Some(announce_app_data("Plain", None)));
    let peer_addr = peer_dest.lock().await.desc.address_hash;

    let our_tp = transport_on(our_port, peer_port).await;
    let us = Us::connect(our_tp, ident()).await;
    tokio::time::sleep(Duration::from_millis(300)).await;

    // One broadcast announce is enough to answer the question for good.
    peer_tp
        .send_announce(&peer_dest, Some(&announce_app_data("Plain", None)))
        .await;

    let deadline = Instant::now() + Duration::from_secs(10);
    while !us.client.has_announced(peer_addr).await && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    assert!(
        us.client.has_announced(peer_addr).await,
        "the announce must be recorded"
    );
    assert_eq!(
        us.client.stamp_cost(peer_addr).await,
        None,
        "and recorded as requiring nothing"
    );
}

/// A peer that cannot answer leaves us no better informed, and the message
/// goes out unstamped exactly as it did before any of this existed.
///
/// The lookup's own time bound is not asserted here: a send to an address with
/// nothing behind it then spends far longer in link-establishment retries, so a
/// wall-clock limit on this test would measure those rather than the lookup.
/// `the_lookup_gives_up_on_a_peer_that_never_answers` covers the bound.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unanswered_peer_leaves_the_message_unstamped() {
    let ports = free_ports(2);
    let us = Us::connect(transport_on(ports[1], ports[0]).await, ident()).await;
    tokio::time::sleep(Duration::from_millis(300)).await;

    // An address with nothing behind it.
    let ghost = AddressHash::new_from_rand(&mut UnwrapErr(getrandom::SysRng));

    // The message is stored before any transmission is attempted, so the
    // outcome this test cares about is visible without waiting out the link
    // retries that follow it — which is most of a minute against an address
    // with nothing behind it.
    let sending = {
        let client = us.client.clone();
        tokio::spawn(async move {
            client
                .send(ghost.as_slice().try_into().unwrap(), "", "anyone there?")
                .await
        })
    };

    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if !us.store.lock().unwrap().all().is_empty() || Instant::now() > deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    sending.abort();

    assert!(
        !us.client.has_announced(ghost).await,
        "nothing ever answered, so nothing may be recorded as known"
    );
    let (_, stamped) = us.only_outbound();
    assert!(!stamped, "an unanswered peer cannot have been stamped for");
}
