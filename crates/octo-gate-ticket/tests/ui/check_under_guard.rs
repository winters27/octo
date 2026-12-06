use octo_gate_ticket::{GatedMutex, Unlocked};

struct GateKey;

struct Locks {
    placement: GatedMutex<()>,
}

async fn check_entry(_unlocked: &mut Unlocked<Locks, GateKey>) {}

async fn bad(unlocked: &mut Unlocked<Locks, GateKey>) {
    let _guard = unlocked.placement.lock_owned(unlocked.loan()).await;
    check_entry(unlocked).await;
}

fn main() {
    let _ = bad;
}
