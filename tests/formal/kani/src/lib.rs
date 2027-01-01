//! Kani proofs over the product's own source files, included by path.
//! Run with `tests/formal/run.sh kani`.
#![cfg(kani)]

#[path = "../../../../src/hpack_tables.rs"]
mod hpack_tables;
#[path = "../../../../src/ipam.rs"]
mod ipam;
#[path = "../../../../src/polled.rs"]
mod polled;
#[path = "../../../../src/vmproto.rs"]
mod vmproto;

mod context {
    #[derive(serde::Serialize, serde::Deserialize, Debug)]
    pub struct Endpoint;
}

mod dns_wire {
    include!("../../../../src/dns_wire.rs");
    include!("dns_wire_proofs.rs");
}

mod h2 {
    include!("../../../../src/h2.rs");
    include!("h2_proofs.rs");
}

mod hpack {
    include!("../../../../src/hpack.rs");
    include!("hpack_proofs.rs");
}

mod ipam_proofs;

mod proto {
    include!("../../../../src/proto.rs");
    include!("proto_proofs.rs");
}

mod vmmemory {
    include!("../../../../src/vmmemory.rs");
    include!("vmmemory_proofs.rs");
}

mod vmproto_proofs;
