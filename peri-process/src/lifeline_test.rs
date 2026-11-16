use super::{encode, Registry, CAPACITY, REGISTER, UNREGISTER};

fn alive(_pgid: libc::pid_t) -> bool {
    true
}

#[test]
fn register_is_idempotent_and_unregister_removes() {
    let mut registry = Registry::new();
    registry.apply(&encode(REGISTER, 4242), alive);
    registry.apply(&encode(REGISTER, 4242), alive);
    registry.apply(&encode(REGISTER, 4343), alive);
    assert_eq!(registry.groups().len(), 2);
    registry.apply(&encode(UNREGISTER, 4242), alive);
    assert_eq!(registry.groups(), &[4343]);
    registry.apply(&encode(UNREGISTER, 4242), alive);
    assert_eq!(registry.groups(), &[4343]);
}

#[test]
fn invalid_records_never_target_init_or_negative_groups() {
    let mut registry = Registry::new();
    for pid in [0, 1, u32::MAX, i32::MAX as u32 + 1] {
        registry.apply(&encode(REGISTER, pid), alive);
    }
    registry.apply(&encode(b'X', 4242), alive);
    assert!(registry.groups().is_empty());
}

#[test]
fn prune_drops_vanished_groups_only() {
    let mut registry = Registry::new();
    for pid in [10, 11, 12, 13] {
        registry.apply(&encode(REGISTER, pid), alive);
    }
    registry.prune(|pgid| pgid % 2 == 0);
    let mut groups = registry.groups().to_vec();
    groups.sort_unstable();
    assert_eq!(groups, vec![10, 12]);
}

#[test]
fn full_table_prunes_before_rejecting_new_groups() {
    let mut registry = Registry::new();
    for pid in 0..CAPACITY as u32 {
        registry.apply(&encode(REGISTER, pid + 2), alive);
    }
    assert_eq!(registry.groups().len(), CAPACITY);
    registry.apply(&encode(REGISTER, 999_999), alive);
    assert!(!registry.groups().contains(&999_999));
    registry.apply(&encode(REGISTER, 999_999), |pgid| pgid != 2);
    assert_eq!(registry.groups().len(), CAPACITY);
    assert!(registry.groups().contains(&999_999));
    assert!(!registry.groups().contains(&2));
}
