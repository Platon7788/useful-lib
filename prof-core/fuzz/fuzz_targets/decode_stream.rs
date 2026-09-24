//! Поток кадров (заголовок, BLOCK, сегменты LZ4, INDEX): обход, дамп и
//! приём в `Capture` не паникуют на любых байтах.
#![no_main]

use libfuzzer_sys::fuzz_target;
use prof_core::Capture;
use prof_core::format::{self, StreamItem};

fuzz_target!(|data: &[u8]| {
    let mut scratch = Vec::new();
    let _ = format::scan_stream(data, &mut scratch, |item| {
        if let StreamItem::Block { bytes, .. } = item {
            let _ = format::BlockMeta::scan(bytes);
        }
    });
    let _ = format::dump(data);
    let mut capture = Capture::new();
    let _ = capture.ingest_stream(data);
});
