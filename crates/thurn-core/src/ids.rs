pub fn new_uid() -> String {
    let mut h = crate::compose::random_hex(16).unwrap_or_else(|_| format!("{:032x}", jiff::Timestamp::now().as_nanosecond()));
    h.replace_range(12..13, "4");
    let variant = u8::from_str_radix(&h[16..17], 16).unwrap() & 3;
    h.replace_range(16..17, ["8", "9", "a", "b"][variant as usize]);
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

#[test]
fn uids_are_v4_shaped() {
    let id = new_uid();
    assert_eq!(id.len(), 36);
    assert_eq!(&id[14..15], "4");
    assert!(matches!(id.as_bytes()[19], b'8' | b'9' | b'a' | b'b'));
    assert_ne!(id, new_uid());
}
