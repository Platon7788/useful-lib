//! Декодер одного блока (сообщение транспорта): разбор записей и приём в
//! `Capture` не паникуют и не зацикливаются на любых байтах.
#![no_main]

use libfuzzer_sys::fuzz_target;
use prof_core::Capture;
use prof_core::format::{BlockMeta, BlockReader};

fuzz_target!(|data: &[u8]| {
    if let Ok(reader) = BlockReader::new(data) {
        for record in reader {
            if record.is_err() {
                break;
            }
        }
    }
    let _ = BlockMeta::scan(data);
    let mut capture = Capture::new();
    capture.ingest_block(data);
    let _ = capture.stats(prof_core::TimeRange::all());
});
