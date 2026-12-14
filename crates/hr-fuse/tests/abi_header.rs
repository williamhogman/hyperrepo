//! `hr_fuse::abi` against the kernel's own header: every size, offset,
//! opcode, flag bit, notify code and errno this crate writes is compiled
//! out of `linux/fuse.h` with the C compiler and compared
//! (R-ENG-KERNEL-FACTS-ARE-VERIFIED). Needs Linux, a C compiler and the
//! header; no root. Two headers are checked when both exist: the one the
//! distribution installs for user space, and the one that ships with the
//! headers of the running kernel.

#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use hr_fuse::abi::{self, Errno, Opcode, init_flags, notify};

/// A C expression and the value this crate uses for it.
fn expected() -> Vec<(String, u64)> {
    let size = |name: &str, len: usize| (format!("sizeof(struct {name})"), len as u64);
    let offset = |of: &str, field: &str, at: u64| (format!("offsetof(struct {of}, {field})"), at);
    let named = |name: &str, value: u64| (name.to_owned(), value);
    let errno = |name: &str, value: Errno| (name.to_owned(), u64::try_from(value.0).unwrap());
    let opcode = |name: &str, value: Opcode| (name.to_owned(), u64::from(value.as_u32()));

    let mut all = vec![
        size("fuse_in_header", abi::IN_HEADER_LEN),
        size("fuse_out_header", abi::OUT_HEADER_LEN),
        size("fuse_attr", abi::ATTR_LEN),
        size("fuse_entry_out", abi::ENTRY_OUT_LEN),
        size("fuse_attr_out", abi::ATTR_OUT_LEN),
        size("fuse_direntplus", abi::DIRENTPLUS_LEN),
        size("fuse_statfs_out", abi::STATFS_OUT_LEN),
        size("fuse_init_in", abi::INIT_IN_LEN),
        size("fuse_init_out", abi::INIT_OUT_LEN),
        size("fuse_interrupt_in", 8),
        // Where `InHeader` and `OutHeader` read and write.
        offset("fuse_in_header", "len", 0),
        offset("fuse_in_header", "opcode", 4),
        offset("fuse_in_header", "unique", 8),
        offset("fuse_in_header", "nodeid", 16),
        offset("fuse_in_header", "uid", 24),
        offset("fuse_in_header", "gid", 28),
        offset("fuse_in_header", "pid", 32),
        offset("fuse_out_header", "len", 0),
        offset("fuse_out_header", "error", 4),
        offset("fuse_out_header", "unique", 8),
        // Where `session::InitRequest::parse` reads.
        offset("fuse_init_in", "major", 0),
        offset("fuse_init_in", "minor", 4),
        offset("fuse_init_in", "max_readahead", 8),
        offset("fuse_init_in", "flags", 12),
        offset("fuse_init_in", "flags2", 16),
        // Where `session::negotiate` writes.
        offset("fuse_init_out", "major", 0),
        offset("fuse_init_out", "minor", 4),
        offset("fuse_init_out", "max_readahead", 8),
        offset("fuse_init_out", "flags", 12),
        offset("fuse_init_out", "max_background", 16),
        offset("fuse_init_out", "congestion_threshold", 18),
        offset("fuse_init_out", "max_write", 20),
        offset("fuse_init_out", "time_gran", 24),
        offset("fuse_init_out", "max_pages", 28),
        offset("fuse_init_out", "map_alignment", 30),
        offset("fuse_init_out", "flags2", 32),
        offset("fuse_init_out", "max_stack_depth", 36),
        offset("fuse_init_out", "request_timeout", 40),
        // Where `abi::statfs_reply` writes.
        offset("fuse_kstatfs", "bsize", 40),
        offset("fuse_kstatfs", "namelen", 44),
        offset("fuse_kstatfs", "frsize", 48),
        named("FUSE_KERNEL_VERSION", u64::from(abi::KERNEL_VERSION)),
        named("FUSE_ROOT_ID", abi::ROOT_ID),
        named("FUSE_MIN_READ_BUFFER", abi::MIN_READ_BUFFER as u64),
        named("FUSE_UNIQUE_RESEND", abi::UNIQUE_RESEND),
        named("FUSE_DEV_IOC_CLONE", u64::from(abi::DEV_IOC_CLONE)),
        named("FUSE_FLUSH", u64::from(abi::FLUSH)),
        named("FUSE_NOTIFY_INVAL_INODE", u64::try_from(notify::INVAL_INODE).unwrap()),
        named("FUSE_NOTIFY_INVAL_ENTRY", u64::try_from(notify::INVAL_ENTRY).unwrap()),
        named("FUSE_NOTIFY_RESEND", u64::try_from(notify::RESEND).unwrap()),
        opcode("FUSE_LOOKUP", Opcode::Lookup),
        opcode("FUSE_FORGET", Opcode::Forget),
        opcode("FUSE_GETATTR", Opcode::Getattr),
        opcode("FUSE_READLINK", Opcode::Readlink),
        opcode("FUSE_OPEN", Opcode::Open),
        opcode("FUSE_READ", Opcode::Read),
        opcode("FUSE_STATFS", Opcode::Statfs),
        opcode("FUSE_RELEASE", Opcode::Release),
        opcode("FUSE_GETXATTR", Opcode::Getxattr),
        opcode("FUSE_LISTXATTR", Opcode::Listxattr),
        opcode("FUSE_INIT", Opcode::Init),
        opcode("FUSE_OPENDIR", Opcode::Opendir),
        opcode("FUSE_READDIR", Opcode::Readdir),
        opcode("FUSE_RELEASEDIR", Opcode::Releasedir),
        opcode("FUSE_ACCESS", Opcode::Access),
        opcode("FUSE_INTERRUPT", Opcode::Interrupt),
        opcode("FUSE_DESTROY", Opcode::Destroy),
        opcode("FUSE_IOCTL", Opcode::Ioctl),
        opcode("FUSE_BATCH_FORGET", Opcode::BatchForget),
        opcode("FUSE_READDIRPLUS", Opcode::Readdirplus),
        errno("ENOENT", Errno::ENOENT),
        errno("EINTR", Errno::EINTR),
        errno("EIO", Errno::EIO),
        errno("ENOTDIR", Errno::ENOTDIR),
        errno("EISDIR", Errno::EISDIR),
        errno("EINVAL", Errno::EINVAL),
        errno("ENOTTY", Errno::ENOTTY),
        errno("EROFS", Errno::EROFS),
        errno("ENOSYS", Errno::ENOSYS),
        errno("ENODATA", Errno::ENODATA),
        errno("ESTALE", Errno::ESTALE),
    ];
    all.extend(init_flags::NAMES.iter().map(|(flag, name)| ((*name).to_owned(), *flag)));
    all
}

/// Compile a program that prints every expression with `header` and run
/// it. `None` when the machine has no C compiler.
fn values_of(header: &Path, scratch: &Path) -> Option<BTreeMap<String, u64>> {
    let mut source = format!(
        "#include <stdio.h>\n#include <stddef.h>\n#include <errno.h>\n#include <sys/ioctl.h>\n\
         #include \"{}\"\nint main(void) {{\n",
        header.display()
    );
    for (expression, _) in expected() {
        writeln!(
            source,
            "  printf(\"%s=%llu\\n\", \"{expression}\", (unsigned long long)({expression}));"
        )
        .unwrap();
    }
    source.push_str("  printf(\"FUSE_KERNEL_MINOR_VERSION=%d\\n\", FUSE_KERNEL_MINOR_VERSION);\n");
    source.push_str("  return 0;\n}\n");
    std::fs::create_dir_all(scratch).unwrap();
    let (c_file, program) = (scratch.join("abi.c"), scratch.join("abi"));
    std::fs::write(&c_file, source).unwrap();
    let compiled = Command::new("cc").arg("-o").arg(&program).arg(&c_file).output().ok()?;
    assert!(compiled.status.success(), "{}", String::from_utf8_lossy(&compiled.stderr));
    let printed = Command::new(&program).output().unwrap();
    assert!(printed.status.success());
    Some(
        String::from_utf8(printed.stdout)
            .unwrap()
            .lines()
            .map(|line| line.split_once('=').unwrap())
            .map(|(name, value)| (name.to_owned(), value.parse().unwrap()))
            .collect(),
    )
}

#[test]
fn the_wire_format_is_the_one_in_the_kernel_header() {
    let release = std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap();
    let headers = [
        PathBuf::from("/usr/include/linux/fuse.h"),
        PathBuf::from(format!(
            "/usr/src/linux-headers-{}/include/uapi/linux/fuse.h",
            release.trim()
        )),
    ];
    let scratch = Path::new(env!("CARGO_TARGET_TMPDIR")).join("abi-header");
    let mut checked = 0;
    for (index, header) in headers.iter().enumerate().filter(|(_, header)| header.exists()) {
        let Some(found) = values_of(header, &scratch.join(index.to_string())) else {
            println!("SKIPPED: needs a C compiler; run it on the Linux VM");
            return;
        };
        let minor = found["FUSE_KERNEL_MINOR_VERSION"];
        assert!(
            minor >= u64::from(abi::MIN_MINOR_VERSION),
            "{} is protocol 7.{minor}",
            header.display()
        );
        for (expression, value) in expected() {
            assert_eq!(found[&expression], value, "{expression} in {}", header.display());
        }
        println!(
            "KERNEL-FACT {}: protocol 7.{minor}, {} sizes, offsets and constants agree with \
             hr_fuse::abi (kernel {})",
            header.display(),
            expected().len(),
            release.trim()
        );
        checked += 1;
    }
    if checked == 0 {
        println!("SKIPPED: needs linux/fuse.h; run it on the Linux VM");
    }
    let _ = std::fs::remove_dir_all(&scratch);
}
