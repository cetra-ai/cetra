#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    cetra_format::fuzz_entry::fuzz_cetra_file(data);
});
