//! INIT negotiation and the c5 configuration.
//!
//! The holder reads the kernel's INIT request and writes the reply this
//! module builds; snapfs later receives the result in the handover
//! ([`crate::holder::Handover`]). Nothing here is a system call.

use crate::FuseError;
use crate::abi::{self, InHeader, Opcode, OutHeader, init_flags};

/// What the kernel and snapfs agreed in INIT. Fixed for the life of the
/// session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Negotiated {
    /// The kernel's protocol minor version. The session itself speaks
    /// `abi::MIN_MINOR_VERSION`: see [`negotiate`].
    pub minor: u32,
    /// The flags in effect: the intersection of what the kernel offered
    /// and what c5 asks for.
    pub flags: u64,
    /// Largest READ reply, in bytes: the `max_read` mount option of
    /// [`C5`], which holds on a kernel of any page size.
    pub max_read: u32,
    /// Pages per request.
    pub max_pages: u16,
    /// `max_background` as sent. The kernel applies it as it is for a
    /// mounter with `CAP_SYS_ADMIN` and caps it at
    /// `/sys/module/fuse/parameters/max_user_bgreq` otherwise, without
    /// saying so.
    pub max_background: u16,
    /// `congestion_threshold` as sent; capped like `max_background`, at
    /// `max_user_congthresh`.
    pub congestion_threshold: u16,
}

/// The mount options and INIT values of configuration c5 (architecture,
/// section 5.3; measured in `spikes/fuse-perop`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct C5 {
    /// Flags to request: `abi::init_flags::REQUIRED`, `ASYNC_READ` and
    /// `NO_EXPORT_SUPPORT`.
    pub want_flags: u64,
    /// `max_background`.
    pub max_background: u16,
    /// `congestion_threshold`.
    pub congestion_threshold: u16,
    /// Request threads, one cloned descriptor each.
    pub threads: u32,
    /// The options string of the mount call, without `fd=`:
    /// `rootmode=40755,user_id=0,group_id=0,default_permissions,max_read=1048576`
    /// and never `allow_other`: overlayfs reads the lower as the mounter.
    /// `max_read` is `abi::MAX_REPLY_PAYLOAD`: INIT bounds a READ in
    /// pages, and only this option bounds it in bytes on a kernel whose
    /// pages are larger than 4 KiB.
    pub mount_options: String,
}

impl C5 {
    /// The configuration for a node. The three numbers come from the
    /// holder's command line, which a service unit renders from the
    /// `snapfs` section of the configuration (`hr holder-args`).
    #[must_use]
    pub fn new(threads: u32, max_background: u16, congestion_threshold: u16) -> C5 {
        C5 {
            want_flags: init_flags::REQUIRED
                | init_flags::ASYNC_READ
                | init_flags::NO_EXPORT_SUPPORT,
            max_background,
            congestion_threshold,
            threads,
            mount_options: format!(
                "rootmode=40755,user_id=0,group_id=0,default_permissions,max_read={}",
                abi::MAX_REPLY_PAYLOAD
            ),
        }
    }
}

/// The kernel's INIT request, as far as negotiation reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InitRequest {
    /// The request's id; the reply repeats it.
    pub unique: u64,
    /// The kernel's protocol major version.
    pub major: u32,
    /// The kernel's protocol minor version.
    pub minor: u32,
    /// The read-ahead the kernel offers, in bytes. A reply can only
    /// lower it.
    pub max_readahead: u32,
    /// Every flag the kernel offers: both words of the request when it
    /// carries `FUSE_INIT_EXT`, the first word otherwise.
    pub flags: u64,
}

impl InitRequest {
    /// Parse an INIT request, header included. A kernel older than
    /// protocol 7.36 sends a shorter body; what it does not send reads as
    /// zero, so that the refusal can name the version.
    pub fn parse(request: &[u8]) -> Result<InitRequest, FuseError> {
        let malformed =
            |detail: &str| FuseError::Malformed { what: "INIT", detail: detail.to_owned() };
        let header =
            InHeader::parse(request).ok_or_else(|| malformed("shorter than its header"))?;
        if header.opcode != Opcode::Init {
            return Err(malformed("the first request of a session is not INIT"));
        }
        let body = request.get(abi::IN_HEADER_LEN..header.len as usize).unwrap_or_default();
        if body.len() < 8 {
            return Err(malformed("shorter than a version"));
        }
        let word = |at: usize| {
            body.get(at..at + 4)
                .map_or(0, |raw| u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]))
        };
        let mut flags = u64::from(word(12));
        if flags & init_flags::INIT_EXT != 0 {
            flags |= u64::from(word(16)) << 32;
        }
        Ok(InitRequest {
            unique: header.unique,
            major: word(0),
            minor: word(4),
            max_readahead: word(8),
            flags,
        })
    }
}

/// Answer the kernel's INIT request.
///
/// `request` is the whole INIT request, header included. Returns the
/// negotiated values and the complete reply to write. Fails with
/// `Unsupported`, and writes nothing, when the kernel's minor version is
/// below `abi::MIN_MINOR_VERSION` or it does not offer a required flag:
/// the message names every missing flag, the tier probe then falls back
/// and `hr doctor` says why (R-ENG-PROBE-DONT-ASSUME).
///
/// The reply states minor version `abi::MIN_MINOR_VERSION`, whatever the
/// kernel's: both sides then use the smaller of the two, which is the
/// version whose formats [`crate::abi`] encodes. It sets exactly the
/// flags of `c5.want_flags` that the kernel offers, `max_write`
/// `abi::MAX_WRITE`, `max_pages` `abi::INIT_MAX_PAGES`, the kernel's own
/// read-ahead, and no request timeout.
pub fn negotiate(request: &[u8], c5: &C5) -> Result<(Negotiated, Vec<u8>), FuseError> {
    let init = InitRequest::parse(request)?;
    if init.major != abi::KERNEL_VERSION || init.minor < abi::MIN_MINOR_VERSION {
        return Err(FuseError::Unsupported(format!(
            "the kernel speaks FUSE protocol {}.{}; snapfs needs {}.{} (Linux 6.9) or later",
            init.major,
            init.minor,
            abi::KERNEL_VERSION,
            abi::MIN_MINOR_VERSION
        )));
    }
    let missing = init_flags::REQUIRED & !init.flags;
    if missing != 0 {
        return Err(FuseError::Unsupported(format!(
            "the kernel (FUSE protocol {}.{}) does not offer {}",
            init.major,
            init.minor,
            init_flags::names(missing).join(", ")
        )));
    }
    if c5.want_flags & init_flags::FORBIDDEN != 0 {
        return Err(FuseError::Malformed {
            what: "c5",
            detail: format!(
                "asks for {}, which snapfs never sets",
                init_flags::names(c5.want_flags & init_flags::FORBIDDEN).join(", ")
            ),
        });
    }
    let flags = c5.want_flags & init.flags;
    let [low, high] =
        [flags & 0xffff_ffff, flags >> 32].map(|half| u32::try_from(half).unwrap_or(0));

    let mut reply = Vec::with_capacity(abi::OUT_HEADER_LEN + abi::INIT_OUT_LEN);
    reply.extend_from_slice(&OutHeader::ok(init.unique, abi::INIT_OUT_LEN).encode());
    reply.extend_from_slice(&abi::KERNEL_VERSION.to_le_bytes());
    reply.extend_from_slice(&abi::MIN_MINOR_VERSION.to_le_bytes());
    reply.extend_from_slice(&init.max_readahead.to_le_bytes());
    reply.extend_from_slice(&low.to_le_bytes());
    reply.extend_from_slice(&c5.max_background.to_le_bytes());
    reply.extend_from_slice(&c5.congestion_threshold.to_le_bytes());
    reply.extend_from_slice(&abi::MAX_WRITE.to_le_bytes());
    // time_gran: one nanosecond.
    reply.extend_from_slice(&1u32.to_le_bytes());
    reply.extend_from_slice(&abi::INIT_MAX_PAGES.to_le_bytes());
    // map_alignment: only read with FUSE_MAP_ALIGNMENT.
    reply.extend_from_slice(&0u16.to_le_bytes());
    reply.extend_from_slice(&high.to_le_bytes());
    // max_stack_depth, request_timeout and the unused tail: zero.
    reply.resize(abi::OUT_HEADER_LEN + abi::INIT_OUT_LEN, 0);

    let negotiated = Negotiated {
        minor: init.minor,
        flags,
        max_read: u32::try_from(abi::MAX_REPLY_PAYLOAD).unwrap_or(u32::MAX),
        max_pages: abi::INIT_MAX_PAGES,
        max_background: c5.max_background,
        congestion_threshold: c5.congestion_threshold,
    };
    Ok((negotiated, reply))
}

/// The kernel's own request timeout must stay off: at its bound the
/// kernel aborts the whole connection, where the holder fails one
/// request with `EIO` (architecture, section 5.7). A server asks for it
/// with `FUSE_REQUEST_TIMEOUT`, which c5 never sets, and an administrator
/// imposes it on every connection with the sysctls
/// `fs.fuse.default_request_timeout` and `fs.fuse.max_request_timeout`:
/// 0 means none, and at the timeout "the connection to the fuse server
/// will be aborted" [web: https://docs.kernel.org/admin-guide/sysctl/fs.html,
/// read 2026-11-19; both are 0 on the rig, and neither was set there,
/// because the VM is shared]. `default_secs` and `max_secs` are their
/// values, `None` where the file does not exist. Returns the refusal
/// when either is set.
pub fn check_kernel_request_timeout(
    default_secs: Option<u32>,
    max_secs: Option<u32>,
) -> Result<(), FuseError> {
    for (name, value) in
        [("default_request_timeout", default_secs), ("max_request_timeout", max_secs)]
    {
        if let Some(secs) = value.filter(|secs| *secs != 0) {
            return Err(FuseError::Unsupported(format!(
                "fs.fuse.{name} is {secs} s: the kernel would abort the whole session at that \
                 bound; set it to 0"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::Errno;

    /// The INIT request of Linux 7.0.0-15-generic (arm64, Ubuntu 26.04),
    /// read from `/dev/fuse` on the rig on 2026-11-19 and printed by
    /// `tests/kernel_facts.rs`: protocol 7.45, read-ahead 128 KiB, flags
    /// `0x73fffffb` and `0x000005ff`: every flag up to bit 42 except
    /// `FUSE_FILE_OPS` (2), `FUSE_MAP_ALIGNMENT` (26), `FUSE_SUBMOUNTS`
    /// (27), the reserved bit 31 and `FUSE_OVER_IO_URING` (41), which
    /// needs `enable_uring=Y`.
    const RIG_INIT: [u8; 104] = rig_init();

    const fn rig_init() -> [u8; 104] {
        let mut request = [0u8; 104];
        // len 104, opcode 26 (INIT), unique 2.
        request[0] = 104;
        request[4] = 26;
        request[8] = 2;
        // major 7, minor 45, max_readahead 0x20000.
        request[40] = 7;
        request[44] = 45;
        request[50] = 2;
        // flags, then flags2.
        request[52] = 0xfb;
        request[53] = 0xff;
        request[54] = 0xff;
        request[55] = 0x73;
        request[56] = 0xff;
        request[57] = 0x05;
        request
    }

    fn c5() -> C5 {
        C5::new(12, 256, 192)
    }

    fn word(reply: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(reply[at..at + 4].try_into().unwrap())
    }

    fn half(reply: &[u8], at: usize) -> u16 {
        u16::from_le_bytes(reply[at..at + 2].try_into().unwrap())
    }

    fn with_flags(flags: u64) -> [u8; 104] {
        let mut request = RIG_INIT;
        request[52..56].copy_from_slice(&u32::try_from(flags & 0xffff_ffff).unwrap().to_le_bytes());
        request[56..60].copy_from_slice(&u32::try_from(flags >> 32).unwrap().to_le_bytes());
        request
    }

    #[test]
    fn c5_never_asks_for_a_forbidden_flag() {
        let c5 = c5();
        assert_eq!(c5.want_flags & init_flags::FORBIDDEN, 0);
        assert!(!c5.mount_options.contains("allow_other"));
        assert!(c5.mount_options.ends_with(",max_read=1048576"));
        assert_eq!((c5.threads, c5.max_background, c5.congestion_threshold), (12, 256, 192));
    }

    #[test]
    fn the_rig_kernel_is_accepted_and_gets_exactly_c5() {
        let init = InitRequest::parse(&RIG_INIT).unwrap();
        assert_eq!((init.unique, init.major, init.minor, init.max_readahead), (2, 7, 45, 1 << 17));
        assert_eq!(init.flags, 0x05ff_73ff_fffb);
        assert_eq!(init_flags::REQUIRED & !init.flags, 0);

        let (negotiated, reply) = negotiate(&RIG_INIT, &c5()).unwrap();
        assert_eq!(
            negotiated,
            Negotiated {
                minor: 45,
                flags: c5().want_flags,
                max_read: 1 << 20,
                max_pages: 256,
                max_background: 256,
                congestion_threshold: 192,
            }
        );
        assert_eq!(negotiated.flags & init_flags::FORBIDDEN, 0);

        // The reply, field by field of fuse_init_out.
        assert_eq!(reply.len(), abi::OUT_HEADER_LEN + abi::INIT_OUT_LEN);
        let header = OutHeader::parse(&reply).unwrap();
        assert_eq!((header.len, header.error, header.unique), (80, 0, 2));
        let body = &reply[abi::OUT_HEADER_LEN..];
        assert_eq!((word(body, 0), word(body, 4)), (7, abi::MIN_MINOR_VERSION));
        assert_eq!(word(body, 8), 1 << 17);
        let flags = u64::from(word(body, 12)) | (u64::from(word(body, 32)) << 32);
        assert_eq!(flags, negotiated.flags);
        assert_eq!((half(body, 16), half(body, 18)), (256, 192));
        assert_eq!((word(body, 20), word(body, 24)), (abi::MAX_WRITE, 1));
        assert_eq!((half(body, 28), half(body, 30)), (256, 0));
        // max_stack_depth, request_timeout and the unused tail.
        assert!(body[36..].iter().all(|byte| *byte == 0));
    }

    #[test]
    fn an_old_or_foreign_protocol_is_refused_with_its_version() {
        let mut old = RIG_INIT;
        old[44] = 39;
        let refused = negotiate(&old, &c5()).unwrap_err();
        assert!(matches!(&refused, FuseError::Unsupported(text) if text.contains("7.39")));
        old[44] = 40;
        assert!(negotiate(&old, &c5()).is_ok());

        let mut major = RIG_INIT;
        major[40] = 8;
        assert!(matches!(negotiate(&major, &c5()), Err(FuseError::Unsupported(_))));

        // Before 7.36 the body is 16 bytes: the version is still read.
        let mut short = RIG_INIT[..56].to_vec();
        short[0] = 56;
        short[44] = 31;
        let refused = negotiate(&short, &c5()).unwrap_err();
        assert!(matches!(&refused, FuseError::Unsupported(text) if text.contains("7.31")));
    }

    #[test]
    fn each_missing_required_flag_is_refused_by_name() {
        let offered = InitRequest::parse(&RIG_INIT).unwrap().flags;
        let mut checked = 0;
        for (flag, name) in init_flags::NAMES {
            if init_flags::REQUIRED & flag == 0 {
                continue;
            }
            checked += 1;
            let refused = negotiate(&with_flags(offered & !flag), &c5()).unwrap_err();
            match refused {
                FuseError::Unsupported(text) => assert!(text.contains(name), "{text}"),
                other => panic!("{name}: {other}"),
            }
        }
        assert_eq!(checked, init_flags::REQUIRED.count_ones());

        // Two missing flags are both named; without FUSE_INIT_EXT the
        // second word is not read, so FUSE_HAS_RESEND is missing too.
        let two = offered & !(init_flags::CACHE_SYMLINKS | init_flags::INIT_EXT);
        let text = negotiate(&with_flags(two), &c5()).unwrap_err().to_string();
        for name in ["FUSE_CACHE_SYMLINKS", "FUSE_INIT_EXT", "FUSE_HAS_RESEND"] {
            assert!(text.contains(name), "{text}");
        }
    }

    #[test]
    fn an_optional_flag_the_kernel_lacks_is_left_out() {
        let offered = InitRequest::parse(&RIG_INIT).unwrap().flags;
        let lacking = offered & !(init_flags::NO_EXPORT_SUPPORT | init_flags::ASYNC_READ);
        let (negotiated, _) = negotiate(&with_flags(lacking), &c5()).unwrap();
        assert_eq!(negotiated.flags, init_flags::REQUIRED);
        // Nothing the kernel offers beyond c5 is ever taken.
        let (all, _) = negotiate(&with_flags(u64::MAX), &c5()).unwrap();
        assert_eq!(all.flags, c5().want_flags);
    }

    #[test]
    fn what_is_not_an_init_request_is_malformed() {
        let mut lookup = RIG_INIT;
        lookup[4] = 1;
        let mut cut = RIG_INIT[..44].to_vec();
        cut[0] = 44;
        let reply = OutHeader::error(2, Errno::EIO).encode();
        for request in [&lookup[..], &cut[..], &RIG_INIT[..60], &reply[..], &[]] {
            assert!(matches!(negotiate(request, &c5()), Err(FuseError::Malformed { .. })));
        }
        let mut forbidden = c5();
        forbidden.want_flags |= 1 << 37;
        let refused = negotiate(&RIG_INIT, &forbidden).unwrap_err();
        assert!(refused.to_string().contains("FUSE_PASSTHROUGH"), "{refused}");
    }

    #[test]
    fn the_kernel_request_timeout_must_be_off() {
        assert!(check_kernel_request_timeout(None, None).is_ok());
        assert!(check_kernel_request_timeout(Some(0), Some(0)).is_ok());
        let default = check_kernel_request_timeout(Some(30), Some(0)).unwrap_err();
        assert!(default.to_string().contains("fs.fuse.default_request_timeout is 30 s"));
        let max = check_kernel_request_timeout(None, Some(60)).unwrap_err();
        assert!(
            matches!(&max, FuseError::Unsupported(text) if text.contains("max_request_timeout"))
        );
    }
}
