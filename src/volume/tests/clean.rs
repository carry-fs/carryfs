use super::*;
use crate::format::crc32c;

/// A cleanly ejected volume whose roots then record one free block too few,
/// which only the full check notices.
fn ejected_with_wrong_free_count() -> BTreeMap<u64, Page> {
    let device = FaultDevice::new(formatted(), MountMode::ReadWrite);
    let media = device.media.clone();
    Volume::open(device).unwrap().eject().unwrap();
    let mut durable = media.borrow().durable.clone();
    for block in [ROOT_A, GEOMETRY.blocks() - 257] {
        let root = &mut durable.get_mut(&block).unwrap().0;
        let free = u64::from_le_bytes(root[120..128].try_into().unwrap()) - 1;
        root[120..128].copy_from_slice(&free.to_le_bytes());
        root[4092..].fill(0);
        let crc = crc32c(&root[..]);
        root[4092..].copy_from_slice(&crc.to_le_bytes());
    }
    durable
}

#[test]
fn only_a_clean_eject_of_the_same_generation_skips_the_check() {
    let durable = ejected_with_wrong_free_count();
    let device = FaultDevice::new(durable.clone(), MountMode::ReadWrite);
    let again = device.with_mode(MountMode::ReadWrite);
    drop(Volume::open(device).unwrap());
    // That mount ended without an eject, so the next one checks again.
    assert!(matches!(Volume::open(again), Err(Error::Corrupt(_))));

    // A record of another generation or volume, or a damaged one, is ignored.
    for byte in [0, 8, 24, 32, 4095] {
        let mut durable = durable.clone();
        durable.get_mut(&CLEAN_BLOCK).unwrap().0[byte] ^= 1;
        let device = FaultDevice::new(durable, MountMode::ReadWrite);
        assert!(
            matches!(Volume::open(device), Err(Error::Corrupt(_))),
            "{byte}"
        );
    }
    let device = FaultDevice::new(durable, MountMode::ReadWrite);
    device.media.borrow_mut().unreadable = Some(CLEAN_BLOCK);
    assert!(matches!(Volume::open(device), Err(Error::Corrupt(_))));
}

#[test]
fn a_failed_record_write_fails_the_eject_but_keeps_the_changes() {
    for event in 0..2 {
        let device = FaultDevice::new(formatted(), MountMode::ReadWrite);
        let media = device.media.clone();
        let mut volume = Volume::open(device).unwrap();
        advance(&mut volume).unwrap();
        media.borrow_mut().events.clear();
        media.borrow_mut().failure = Some(Failure {
            event,
            whole_mask: 0,
            tear: None,
        });
        assert!(volume.mark_clean().is_err());
        assert!(volume.is_faulted());
        drop(volume);
        media.borrow_mut().crash();
        recovered(media.borrow().durable.clone(), 2, 2);
    }
}

#[test]
fn a_background_check_counts_only_for_the_generation_it_read() {
    let device = FaultDevice::new(formatted(), MountMode::ReadWrite);
    let mut reader = device.with_mode(MountMode::ReadOnly);
    let again = device.with_mode(MountMode::ReadWrite);
    Volume::open(device).unwrap().eject().unwrap();
    let mut volume = Volume::open(again).unwrap();
    volume.set_deferred_checkpoints(true).unwrap();
    assert!(!volume.needs_check());

    let check = volume.pending_check().unwrap();
    check.run(&mut reader).unwrap();
    advance(&mut volume).unwrap();
    assert!(volume.needs_check());
    // Whatever a check overtaken by a publication found says nothing.
    for result in [Ok(()), Err(Error::Corrupt("reused page"))] {
        assert!(!volume.finish_check(&check, result).unwrap());
    }
    assert!(volume.needs_check() && !volume.is_faulted());

    volume.sync().unwrap();
    let check = volume.pending_check().unwrap();
    // A failed read is not damage.
    let failed = Err(Error::io("read", std::io::Error::other("unplugged")));
    assert!(volume.finish_check(&check, failed).is_err());
    assert!(volume.needs_check() && !volume.is_faulted());
    let result = check.run(&mut reader);
    assert!(volume.finish_check(&check, result).unwrap());
    assert!(!volume.needs_check() && volume.pending_check().is_none());
}

#[test]
fn a_background_check_that_finds_damage_stops_writes_and_the_next_open() {
    let device = FaultDevice::new(ejected_with_wrong_free_count(), MountMode::ReadWrite);
    let media = device.media.clone();
    let mut reader = device.with_mode(MountMode::ReadOnly);
    let mut volume = Volume::open(device).unwrap();
    let check = volume.pending_check().unwrap();
    let result = check.run(&mut reader);
    assert!(matches!(
        volume.finish_check(&check, result),
        Err(Error::Corrupt(_))
    ));
    assert!(advance(&mut volume).is_err());
    assert!(volume.mark_clean().is_err());
    drop(volume);
    media.borrow_mut().crash();
    let again = FaultDevice::new(media.borrow().durable.clone(), MountMode::ReadWrite);
    assert!(matches!(Volume::open(again), Err(Error::Corrupt(_))));
}
