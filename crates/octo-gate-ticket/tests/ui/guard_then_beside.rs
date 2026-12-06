use octo_gate_ticket::{GatedMutex, Unlocked};

struct GateKey;

struct Locks {
    placement: GatedMutex<()>,
}

async fn bad(unlocked: &mut Unlocked<Locks, GateKey>) {
    let _guard = unlocked.placement.lock_owned(unlocked.loan()).await;
    let (_run, _beside) = unlocked.beside();
}

fn main() {
    let _ = bad;
}
