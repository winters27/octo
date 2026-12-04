//! The mount table, the holder record and the stat line.

use crate::class::{FsClass, classify, mount_of, parse_mountinfo};
use crate::holder::{Holder, describe_bytes, mark};
use crate::host::start_ticks_of;

const TABLE: &str = "\
22 1 0:21 / /proc rw,nosuid - proc proc rw
25 1 8:1 / / rw,relatime shared:1 - ext4 /dev/sda1 rw
30 25 0:40 / /mnt/nfs rw,relatime - nfs nas:/vol rw,vers=4.2,local_lock=none
31 25 0:41 / /mnt/nfs-nolock rw,relatime - nfs nas:/vol rw,vers=3,nolock,local_lock=all
32 25 0:42 / /mnt/smb rw - cifs //nas/share rw,vers=3.0
33 25 0:43 / /mnt/smb-nobrl rw - cifs //nas/share rw,vers=3.0,nobrl
34 25 0:44 / /mnt/c rw,noatime - 9p drvfs rw,dirsync,aname=drvfs;path=C:\\;uid=0;gid=0,mmap,access=client
35 25 0:45 / /mnt/plan9 rw - 9p share rw,trans=virtio
36 25 0:46 / /mnt/sshfs rw - fuse.sshfs me@box:/srv rw,user_id=0
37 25 0:47 / /mnt/user rw - fuse.shfs shfs rw,user_id=0
38 25 0:48 / /mnt/pool rw - fuse.mergerfs a:b rw
39 25 0:49 / /tank rw - zfs tank rw,xattr
40 25 0:50 / /data rw - btrfs /dev/sdb rw
41 25 0:51 / /var/lib/docker/overlay rw - overlay overlay rw,lowerdir=/a
42 25 0:52 / /run rw - tmpfs tmpfs rw
43 25 0:53 / /mnt/virt rw - virtiofs share rw
44 25 0:54 / /mnt/ceph rw - ceph 10.0.0.1:/ rw
45 25 8:17 / /mnt/usb rw - fuseblk /dev/sdb1 rw
46 25 0:56 / /secret rw - ecryptfs /home/me/.Private rw
47 25 0:57 / /vault rw - fuse.gocryptfs /mnt/nfs/cipher rw
48 25 0:58 / /bound rw - fuse.bindfs /nowhere rw
49 25 8:49 / /media/My\\040Music rw - ext4 /dev/sdd1 rw
50 25 0:59 / /loop rw - fuse.bindfs /loop rw
51 25 0:60 / /mnt/wsl rw - drvfs C: rw
this line is not a mount
";

fn class(folder: &str) -> FsClass {
    let mounts = parse_mountinfo(TABLE);
    let visible = |path: &str| ["/home/me/.Private", "/mnt/nfs/cipher", "/loop"].contains(&path);
    classify(&mounts, folder, &visible).0
}

#[test]
fn every_kind_of_folder_gets_its_class() {
    let cases = [
        ("/", FsClass::Local),
        ("/home/me/library", FsClass::Local),
        ("/mnt/nfs/octo", FsClass::Shared),
        ("/mnt/nfs-nolock/octo", FsClass::HostLocal),
        ("/mnt/smb/octo", FsClass::Shared),
        ("/mnt/smb-nobrl/octo", FsClass::HostLocal),
        ("/mnt/c/Users/octo", FsClass::Shared),
        ("/mnt/wsl/octo", FsClass::Shared),
        ("/mnt/plan9/octo", FsClass::HostLocal),
        ("/mnt/sshfs/octo", FsClass::HostLocal),
        ("/mnt/user/appdata/octo", FsClass::Local),
        ("/mnt/pool/octo", FsClass::Local),
        ("/tank/octo", FsClass::Local),
        ("/data/octo", FsClass::Local),
        ("/var/lib/docker/overlay/octo", FsClass::Local),
        ("/run/octo", FsClass::Local),
        ("/mnt/virt/octo", FsClass::HostLocal),
        ("/mnt/ceph/octo", FsClass::HostLocal),
        ("/mnt/usb/octo", FsClass::Local),
        ("/media/My Music/octo", FsClass::Local),
    ];
    for (folder, expected) in cases {
        assert_eq!(class(folder), expected, "{folder}");
    }
}

#[test]
fn a_stacked_folder_takes_the_class_of_a_visible_source_or_keeps_an_owner_file() {
    // ecryptfs over a local folder it can see: local.
    assert_eq!(class("/secret/octo"), FsClass::Local);
    // gocryptfs over an NFS share: an owner file.
    assert_eq!(class("/vault/octo"), FsClass::HostLocal);
    // bindfs whose source cannot be seen: an owner file.
    assert_eq!(class("/bound/octo"), FsClass::HostLocal);
    // bindfs over itself: an owner file, and no endless walk.
    assert_eq!(class("/loop/octo"), FsClass::HostLocal);
}

#[test]
fn stacks_deeper_than_four_keep_an_owner_file() {
    let table = "\
1 0 8:1 / / rw - ext4 /dev/sda1 rw
2 1 0:2 / /s1 rw - fuse.bindfs / rw
3 1 0:3 / /s2 rw - fuse.bindfs /s1 rw
4 1 0:4 / /s3 rw - fuse.bindfs /s2 rw
5 1 0:5 / /s4 rw - fuse.bindfs /s3 rw
6 1 0:6 / /s5 rw - fuse.bindfs /s4 rw
";
    let mounts = parse_mountinfo(table);
    let all = |_: &str| true;
    assert_eq!(classify(&mounts, "/s4/octo", &all).0, FsClass::Local);
    assert_eq!(classify(&mounts, "/s5/octo", &all).0, FsClass::HostLocal);
}

#[test]
fn the_longest_mount_point_wins_and_a_later_line_wins_a_tie() {
    let table = "\
1 0 8:1 / / rw - ext4 /dev/sda1 rw
2 1 8:2 / /config rw - ext4 /dev/sdb1 rw
3 1 0:9 / /config rw - nfs nas:/octo rw,nolock
4 1 0:10 / /configs rw - tmpfs tmpfs rw
";
    let mounts = parse_mountinfo(table);
    let mount = mount_of(&mounts, "/config/library").expect("a mount");
    assert_eq!(mount.fstype, "nfs");
    assert_eq!(mount_of(&mounts, "/configs/x").expect("a mount").fstype, "tmpfs");
    assert_eq!(mount_of(&mounts, "/configx").expect("a mount").fstype, "ext4");
}

#[test]
fn escaped_fields_and_bad_lines_parse_as_the_kernel_meant() {
    let mounts = parse_mountinfo(TABLE);
    assert!(mounts.iter().any(|m| m.mount_point == "/media/My Music"));
    assert!(mounts.iter().all(|m| !m.mount_point.contains("not")));
    let drvfs = mounts.iter().find(|m| m.mount_point == "/mnt/c").expect("drvfs");
    assert!(drvfs.options.contains("aname=drvfs;path=C:\\;"));
    assert_eq!(drvfs.major, 0);
    assert_eq!(
        classify(&[], "/config", &|_| true),
        (FsClass::HostLocal, "unknown".to_string())
    );
}

#[test]
fn a_holder_record_round_trips_at_one_length() {
    let holder = Holder {
        host: "octo-7f3a".to_string(),
        boot_id: "b-1".to_string(),
        instance: "abc".to_string(),
        pid: 1,
        start_ticks: 99,
        beat: 0,
    };
    let later = Holder {
        beat: 123_456,
        ..holder.clone()
    };
    assert_eq!(holder.record().len(), later.record().len());
    assert_eq!(Holder::parse(&later.record()), Some(later.clone()));
    assert_eq!(later.describe(), "octo-7f3a (process 1)");
    assert_eq!(Holder::parse("not a record"), None);
    assert_eq!(Holder::parse("octo-store-holder 1\nhost=x\nbeat=1\n"), None);
    assert_ne!(mark(holder.record().as_bytes()), mark(later.record().as_bytes()));
    assert_eq!(mark(b"junk"), mark(b"junk"));
    assert_eq!(describe_bytes(b"junk"), "another server");
    let newline = Holder {
        host: "a\nb".to_string(),
        ..holder
    };
    assert_eq!(
        Holder::parse(&newline.record()).map(|h| h.host),
        Some("a b".to_string())
    );
}

#[test]
fn the_start_time_is_read_after_the_last_bracket() {
    let stat = "1234 (octo (srv)) S 1 1234 1234 0 -1 4194560 100 0 0 0 5 3 0 0 20 0 8 0 987654 123 456";
    assert_eq!(start_ticks_of(stat), Some(987_654));
    assert_eq!(start_ticks_of("1234 (short) S 1"), None);
}
