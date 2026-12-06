use octo_gate_ticket::{GatedOwnedSemaphorePermit, GatedSemaphore, Unlocked};

struct GateKey;

struct Locks {
    download: GatedSemaphore,
}

async fn check_entry(_unlocked: &mut Unlocked<Locks, GateKey>) {}

async fn bad<'a>(
    unlocked: &'a mut Unlocked<Locks, GateKey>,
    slot: &mut Option<GatedOwnedSemaphorePermit<'a>>,
) {
    *slot = Some(unlocked.download.acquire_owned(unlocked.loan()).await.unwrap());
    *slot = None;
    check_entry(unlocked).await;
}

fn main() {
    let _ = bad;
}
