//! What the holder and a snapfs pass between them, without a mount: the
//! node table memfd and the packets of the holder socket with their
//! descriptors. Needs Linux; no root.

#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::fs::File;
use std::os::fd::OwnedFd;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

use hr_fuse::FuseError;
use hr_fuse::holder::{
    Handover, HandoverBatch, MAX_PACKET_LEN, MAX_THREADS, PacketKind, RequestAge, packet,
    split_packet,
};
use hr_fuse::linux;
use hr_fuse::session::Negotiated;

const RESERVE: u64 = 1 << 20;

#[test]
fn node_table_memory_is_shared_grows_in_place_and_never_shrinks() {
    let memfd = linux::node_memfd(RESERVE).unwrap();
    let writer = linux::map_node_memfd(&memfd, RESERVE).unwrap();
    let reader = linux::map_node_memfd(&memfd, RESERVE).unwrap();
    assert_eq!((writer.reserved_words(), writer.words().len()), (1 << 17, 0));

    // One mapping grows and writes; the other sees the words once it
    // looks at the size again, and the first never moved.
    writer.grow(1024).unwrap();
    writer.words()[1000].store(0xfeed, Ordering::Release);
    let base = writer.words().as_ptr();
    assert!(reader.words().is_empty());
    reader.grow(1).unwrap();
    assert_eq!(reader.words().len(), 1024);
    assert_eq!(reader.words()[1000].load(Ordering::Acquire), 0xfeed);
    reader.words()[1001].store(7, Ordering::Release);
    writer.grow(4096).unwrap();
    writer.grow(16).unwrap();
    assert_eq!((writer.words().len(), writer.words().as_ptr()), (4096, base));
    assert_eq!(writer.words()[1001].load(Ordering::Acquire), 7);

    // A mapping made later starts at the memfd's size, not at zero and
    // not at what anyone tells it.
    let later = linux::map_node_memfd(&memfd, RESERVE).unwrap();
    assert_eq!(later.words().len(), 4096);
    assert_eq!(later.words()[1000].load(Ordering::Acquire), 0xfeed);
    // A smaller reservation maps and uses no more than itself.
    let small = linux::map_node_memfd(&memfd, 8192).unwrap();
    assert_eq!((small.words().len(), small.reserved_words()), (1024, 1024));
    assert!(matches!(small.grow(1025), Err(FuseError::Mem(_))));

    // The whole reservation is usable; one word more is refused.
    writer.grow(1 << 17).unwrap();
    writer.words()[(1 << 17) - 1].store(1, Ordering::Release);
    assert!(matches!(writer.grow((1 << 17) + 1), Err(FuseError::Mem(_))));

    // Nobody can shrink it under a mapping: the memfd is sealed.
    let file = File::from(memfd.try_clone().unwrap());
    assert!(file.set_len(0).is_err());
    assert_eq!(file.metadata().unwrap().len(), RESERVE);

    // Refused: a descriptor that is not a sealed memfd, a reservation
    // that is not whole words.
    let plain = OwnedFd::from(File::open("/dev/null").unwrap());
    assert!(matches!(linux::map_node_memfd(&plain, RESERVE), Err(FuseError::Mem(_))));
    for bad in [0, 12] {
        assert!(matches!(linux::node_memfd(bad), Err(FuseError::Mem(_))));
        assert!(matches!(linux::map_node_memfd(&memfd, bad), Err(FuseError::Mem(_))));
    }
}

fn hello(threads: u16) -> Handover {
    Handover {
        session: 0x1122_3344_5566_7788,
        negotiated: Negotiated {
            minor: 45,
            flags: 0xc0_41c6_2001,
            max_read: 1 << 20,
            max_pages: 256,
            max_background: 256,
            congestion_threshold: 192,
        },
        threads,
        node_table_reserve: RESERVE,
        park_timeout_ms: 10_000,
    }
}

#[test]
fn packets_carry_their_bytes_and_descriptors_and_a_closed_peer_reads_as_empty() {
    let dir = support::scratch("packets");
    let path = dir.join("holder.sock");
    let listener = linux::listen(&path).unwrap();
    assert_eq!(
        linux::poll_readable(&[&listener], Some(Duration::from_millis(10))).unwrap(),
        [false]
    );
    let client = linux::connect(&path).unwrap();
    assert_eq!(linux::poll_readable(&[&listener], Some(Duration::ZERO)).unwrap(), [true]);
    let server = linux::accept(&listener, Duration::from_millis(200)).unwrap();

    // A packet with two descriptors: the receiver's copies name the same
    // memory.
    let memfd = linux::node_memfd(RESERVE).unwrap();
    let ours = linux::map_node_memfd(&memfd, RESERVE).unwrap();
    ours.grow(8).unwrap();
    ours.words()[3].store(42, Ordering::Release);
    linux::send_packet(&server, &packet(PacketKind::Hello, b"body"), &[&memfd, &memfd]).unwrap();
    let mut body = Vec::new();
    assert_eq!(linux::poll_readable(&[&client], None).unwrap(), [true]);
    let fds = linux::recv_packet(&client, &mut body).unwrap();
    assert_eq!(split_packet(&body).unwrap(), (Some(PacketKind::Hello), &b"body"[..]));
    assert_eq!(fds.len(), 2);
    let theirs = linux::map_node_memfd(&fds[1], RESERVE).unwrap();
    assert_eq!(theirs.words()[3].load(Ordering::Acquire), 42);

    // Packets keep their boundaries, in both directions, up to the
    // largest the protocol has; a longer one is refused by the receiver.
    linux::send_packet(&client, &packet(PacketKind::Serving, &[]), &[]).unwrap();
    linux::send_packet(&client, &vec![7u8; MAX_PACKET_LEN], &[]).unwrap();
    assert!(linux::recv_packet(&server, &mut body).unwrap().is_empty());
    assert_eq!(body, [5, 0, 0, 0]);
    linux::recv_packet(&server, &mut body).unwrap();
    assert_eq!(body.len(), MAX_PACKET_LEN);
    linux::send_packet(&client, &vec![7u8; MAX_PACKET_LEN + 1], &[]).unwrap();
    assert!(matches!(linux::recv_packet(&server, &mut body), Err(FuseError::Malformed { .. })));
    // One message carries 253 descriptors and no more: the bound behind
    // `holder::MAX_THREADS`.
    let most: Vec<_> = std::iter::repeat_n(&memfd, usize::from(MAX_THREADS) + 1).collect();
    linux::send_packet(&client, b"kind", &most).unwrap();
    assert_eq!(linux::recv_packet(&server, &mut body).unwrap().len(), 253);
    let too_many: Vec<_> = std::iter::repeat_n(&memfd, 254).collect();
    assert!(linux::send_packet(&client, b"kind", &too_many).is_err());

    // A peer that stops reading cannot hold the accepting side for
    // longer than its send bound.
    let begun = Instant::now();
    let stuck = (0..64).find_map(|_| linux::send_packet(&server, &[7u8; 60_000], &[]).err());
    assert!(stuck.is_some(), "64 unread packets must fill the socket");
    assert!(begun.elapsed() < Duration::from_secs(20));

    // A closed peer: an empty packet for the reader, an error and no
    // signal for the writer.
    drop(server);
    while !linux::recv_packet(&client, &mut body).unwrap().is_empty() || !body.is_empty() {}
    assert_eq!(linux::poll_readable(&[&client], Some(Duration::ZERO)).unwrap(), [true]);
    assert!(linux::send_packet(&client, &packet(PacketKind::Release, &[]), &[]).is_err());

    // A path that is not a socket, or too long for one.
    assert!(linux::connect(&dir.join("absent.sock")).is_err());
    assert!(linux::listen(&dir.join("x".repeat(120))).is_err());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn attach_reads_a_handover_and_tells_a_refusal_from_a_broken_one() {
    let dir = support::scratch("attach");
    let path = dir.join("holder.sock");
    let listener = linux::listen(&path).unwrap();
    let memfd = linux::node_memfd(RESERVE).unwrap();
    let batch = HandoverBatch {
        forgets: vec![vec![1; 48], vec![2; 56]],
        ages: vec![RequestAge { key: 6, age_ms: 1500 }, RequestAge { key: 8, age_ms: 20 }],
    };

    // A stand-in holder: the handover of three threads, then one with a
    // descriptor missing, then a refusal.
    let holder = {
        let batch = batch.clone();
        thread::spawn(move || {
            for descriptors in [3, 2] {
                let connection = linux::accept(&listener, Duration::from_secs(5)).unwrap();
                let mut fds = vec![&memfd; descriptors + 1];
                for packet in batch.packets(&hello(3)) {
                    linux::send_packet(&connection, &packet, &fds).unwrap();
                    fds.clear();
                }
            }
            drop(linux::accept(&listener, Duration::from_secs(5)).unwrap());
        })
    };

    let attached = linux::attach(&path).unwrap();
    assert_eq!((attached.handover, attached.batch), (hello(3), batch));
    assert_eq!(attached.descriptors.len(), 3);
    let table = linux::map_node_memfd(&attached.node_table, attached.handover.node_table_reserve);
    assert_eq!(table.unwrap().reserved_words(), 1 << 17);

    assert!(matches!(linux::attach(&path), Err(FuseError::Malformed { .. })));
    let refused = linux::attach(&path).unwrap_err();
    assert!(refused.to_string().contains("another snapfs is attached"), "{refused}");
    assert!(matches!(refused, FuseError::Os { .. }));
    holder.join().unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
}
