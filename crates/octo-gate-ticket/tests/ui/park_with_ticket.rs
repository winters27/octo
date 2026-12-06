mod gate {
    use octo_gate_ticket::{TicketCell, WakeTicket};

    pub struct GateKey {
        _private: (),
    }

    pub fn probe_ticket() -> WakeTicket<GateKey> {
        let cell = TicketCell::new();
        WakeTicket::new(cell, None, GateKey { _private: () })
    }
}

use octo_gate_ticket::Park;

fn main() {
    let ticket = gate::probe_ticket();
    let park = Park::new("queued-item", ticket);
    assert_eq!(*park.item(), "queued-item");
}
