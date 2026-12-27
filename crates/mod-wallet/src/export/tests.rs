use crate::csv::CsvLine;
use kit_db::Uuid;

use super::{Row, write_line};

/// The bytes of the staff ledger export.
#[test]
fn a_ledger_line_is_written_exactly() {
    let at = "2026-12-13T09:30:00.987654Z".parse().expect("instant");
    let mut line = CsvLine::default();
    let mut row: Row = (
        Uuid::nil(),
        at,
        Uuid::nil(),
        "topup".to_owned(),
        500_000,
        "IRR".to_owned(),
        Some(1_500_000),
        "payment".to_owned(),
        Uuid::nil(),
        None,
        Some("=شارژ، \"دستی\", ۱".to_owned()),
    );
    write_line(&mut line, &row).expect("line");
    let id = "00000000-0000-0000-0000-000000000000";
    assert_eq!(
        line.as_row()[0],
        format!(
            "{id},2026-12-13T09:30:00Z,{id},topup,500000,IRR,1500000,payment,{id},,\
             \"'=شارژ، \"\"دستی\"\", ۱\""
        )
    );
    // The buffer is reused: empty optional cells keep their places.
    (row.6, row.9, row.10) = (None, Some(Uuid::nil()), None);
    write_line(&mut line, &row).expect("line");
    assert_eq!(
        line.as_row()[0],
        format!("{id},2026-12-13T09:30:00Z,{id},topup,500000,IRR,,payment,{id},{id},")
    );
}
