use wiredesk_core::error::{Result, WireDeskError};
use wiredesk_protocol::packet::Packet;

// Keep the existing transport error categories: an abandoned partial frame
// is also an idle tick for the link supervisor, a BLE reassembly error ends
// the link, and a bad COBS/packet frame counts towards the storm threshold.
pub(crate) const PARTIAL_FRAME_TIMEOUT: &str = "recv timeout (partial frame abandoned)";
pub(crate) const BLE_REASSEMBLY: &str = "BLE reassembly: ";

/// Did recv discard a frame, as opposed to just waiting on a quiet link?
/// The opcode of a damaged frame cannot be trusted.
pub fn discarded_frame(error: &WireDeskError) -> bool {
    match error {
        WireDeskError::Protocol(_) => true,
        WireDeskError::Transport(m) => m == PARTIAL_FRAME_TIMEOUT || m.starts_with(BLE_REASSEMBLY),
        _ => false,
    }
}

pub trait Transport: Send {
    fn send(&mut self, packet: &Packet) -> Result<()>;
    fn recv(&mut self) -> Result<Packet>;
    fn is_connected(&self) -> bool;
    fn name(&self) -> &'static str;

    /// Whether `send` returns once the OS has *queued* the bytes rather than
    /// once the link has carried them.
    ///
    /// Serial writes block on the UART, so a sender that paces its writes
    /// paces the wire. RFCOMM and BLE hand data to the Bluetooth stack, which
    /// takes tens of KB before a write blocks — a sender pacing its writes
    /// there only paces how fast that hidden queue fills, and anything urgent
    /// written after it waits for the whole queue. Such a link needs feedback
    /// from the receiving side to be paced at all (see `RxProgress`).
    fn buffers_sends(&self) -> bool {
        false
    }

    /// Create a separate handle to the same underlying channel for use in
    /// another thread (e.g., reader and writer halves). The new handle has
    /// its own decoder state — reads on one don't affect reads on the other.
    fn try_clone(&self) -> Result<Box<dyn Transport>>;
}

impl Transport for Box<dyn Transport> {
    fn send(&mut self, packet: &Packet) -> Result<()> {
        (**self).send(packet)
    }
    fn recv(&mut self) -> Result<Packet> {
        (**self).recv()
    }
    fn is_connected(&self) -> bool {
        (**self).is_connected()
    }
    fn name(&self) -> &'static str {
        (**self).name()
    }
    fn buffers_sends(&self) -> bool {
        (**self).buffers_sends()
    }
    fn try_clone(&self) -> Result<Box<dyn Transport>> {
        (**self).try_clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bluetooth::fragment::Reassembler;

    #[test]
    fn ble_frame_errors_are_distinct_from_an_idle_or_closed_link() {
        let err = Reassembler::new().feed_chunk(&[]).unwrap_err();
        assert!(discarded_frame(&WireDeskError::Transport(format!(
            "{BLE_REASSEMBLY}{err}"
        ))));
        for msg in [
            "BLE packet parse: bad magic",
            "BLE COBS decode: truncated data",
        ] {
            assert!(discarded_frame(&WireDeskError::Protocol(msg.into())));
        }
        for msg in [
            "recv timeout",
            "disconnected",
            "BLE notification channel closed",
        ] {
            assert!(!discarded_frame(&WireDeskError::Transport(msg.into())));
        }
    }
}
