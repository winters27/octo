use octo_gate_ticket::{GatedMutex, LockOnly, Unlocked};

struct GateKey;

struct Locks {
    placement: GatedMutex<()>,
}

async fn check_entry(_unlocked: &mut Unlocked<Locks, GateKey>) {}

async fn bad(child: &mut LockOnly<Locks, GateKey>) {
    let _ = &child.placement;
    check_entry(child).await;
}

fn main() {
    let _ = bad;
}
