// SPDX-License-Identifier: MIT
//! Re-exports the pure-`std` non-blocking `tb520fu-asr.sock` client for Live Captions.

pub use tb520fu_osk::asr_client::{parse_wire_line, AsrClient, AsrClientMsg, MAX_ASR_LINE_BYTES};
