//! The other side of the connection is not trusted: any bytes must give a message or an error.
use airlink_proto::{Envelope, Message};
use proptest::prelude::*;

fn varint(mut v: u64) -> Vec<u8> {
    let mut o = Vec::new();
    while v >= 0x80 {
        o.push(v as u8 | 0x80);
        v >>= 7;
    }
    o.push(v as u8);
    o
}

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]
    #[test]
    fn any_bytes_decode_or_fail(b in prop::collection::vec(any::<u8>(), 0..400)) {
        if let Ok(m) = Envelope::decode(&*b) {
            let again = Envelope::decode(&*m.encode_to_vec()).unwrap();
            prop_assert_eq!(again.encode_to_vec(), m.encode_to_vec());
        }
    }
    /// Valid field headers reach deeper than random bytes.
    #[test]
    fn any_fields_decode_or_fail(f in prop::collection::vec((1u32..80, prop::collection::vec(any::<u8>(), 0..40)), 0..12)) {
        let mut b = Vec::new();
        for (tag, data) in f {
            b.extend(varint((u64::from(tag) << 3) | 2));
            b.extend(varint(data.len() as u64));
            b.extend(data);
        }
        let _ = Envelope::decode(&*b);
    }
}
