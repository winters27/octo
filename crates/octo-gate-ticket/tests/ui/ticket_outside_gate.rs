mod gate {
    pub struct GateKey {
        _private: (),
    }
}

use octo_gate_ticket::{TicketCell, WakeTicket};

fn main() {
    let cell = TicketCell::new();
    let _ticket: WakeTicket<gate::GateKey> = WakeTicket::new(cell, None, gate::GateKey { _private: () });
}
