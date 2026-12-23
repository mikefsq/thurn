use super::*;

#[test]
fn free_busy_periods() {
    let ics = "BEGIN:VCALENDAR\r\nMETHOD:REPLY\r\nBEGIN:VFREEBUSY\r\nFREEBUSY;FBTYPE=BUSY:20261210T100000Z/20261210T110000Z,20261210T150000Z/PT30M\r\nFREEBUSY;FBTYPE=BUSY-TENTATIVE:20261210T120000Z/PT1H\r\nFREEBUSY;FBTYPE=FREE:20261210T130000Z/PT1H\r\nEND:VFREEBUSY\r\nEND:VCALENDAR\r\n";
    let b = busy_times(ics).unwrap();
    assert_eq!(b.len(), 3);
    assert_eq!(b[0].end.duration_since(b[0].start), SignedDuration::from_hours(1));
    assert_eq!(b[1].kind, "BUSY-TENTATIVE");
    assert_eq!(b[2].end.duration_since(b[2].start), SignedDuration::from_mins(30));
    assert!(busy_times("").is_none());
}
