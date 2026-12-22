//! What a staff search box finds, for the customer list and [`crate::UserDirectoryService`].
//!
//! Every branch reads an index, so the cost follows the number of matches, not of accounts. A word that
//! many share (`gmail`, `com`, one letter) still reads all of its matches. Found are:
//! - names and e-mail addresses by the start of their words, in any order (`rez sar` finds «Sara
//!   Rezaei», `rezaei@exam` finds `ali.rezaei@example.com`);
//! - phone numbers by their first or last digits, in any notation, from three digits of the number
//!   on: fewer would match a large part of all accounts.
//!
//! Text from the middle of a word is not found: that needs a scan of every row or the `pg_trgm`
//! extension, which the app's database role may not be allowed to install.

/// Ids of the users that match. `$1` is the text for names and e-mails (NULL: phones only); `$2`
/// to `$4` are the bounds of [`PhoneNeedle`] (NULL: no phone search).
pub(crate) const MATCHES: &str = "
    SELECT u.id FROM auth.users u WHERE auth.search_words(u.display_name) @@ auth.search_query($1)
    UNION
    SELECT i.user_id FROM auth.identities i
     WHERE i.kind = 'email' AND auth.search_words(i.value) @@ auth.search_query($1)
    UNION
    SELECT i.user_id FROM auth.identities i
     WHERE i.kind = 'phone' AND i.value COLLATE \"C\" >= $2 AND i.value COLLATE \"C\" < $2 || ':'
    UNION
    SELECT i.user_id FROM auth.identities i
     WHERE i.kind = 'phone' AND i.value COLLATE \"C\" >= $3 AND i.value COLLATE \"C\" < $3 || ':'
    UNION
    SELECT i.user_id FROM auth.identities i
     WHERE i.kind = 'phone' AND reverse(i.value) COLLATE \"C\" >= $4
       AND reverse(i.value) COLLATE \"C\" < $4 || ':'";

/// Fewer digits of a number than this say too little: they would match a large part of all numbers.
const MIN_DIGITS: usize = 3;
/// The country code of numbers written without one.
const HOME: &str = "98";

/// A typed phone number or part of one, as the starts it can have. Stored numbers look like
/// `+989121234567`; `:` follows the digits in ASCII, so `x <= value < x:` means "starts with x".
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PhoneNeedle {
    /// The digits with their country code.
    pub international: Option<String>,
    /// The digits as a national number.
    pub national: Option<String>,
    /// The last digits, reversed.
    pub ending: Option<String>,
}

impl PhoneNeedle {
    /// Reads digits, `+`, spaces and dashes (Persian and Arabic-Indic digits too). The start of a number
    /// is looked up without leading zeros, so `0912...` finds `+98912...`; its end as typed, so `0012`
    /// finds `...0012`. `None` for any other text.
    pub(crate) fn parse(needle: &str) -> Option<Self> {
        let typed = phone_digits(needle)?;
        let digits = typed.trim_start_matches('0');
        let enough = digits.len() >= MIN_DIGITS;
        // The home country code is on nearly every number: it does not count as a digit of it.
        let known = digits.strip_prefix(HOME).unwrap_or(digits).len();
        Some(Self {
            international: (known >= MIN_DIGITS).then(|| format!("+{digits}")),
            national: enough.then(|| format!("+{HOME}{digits}")),
            ending: (typed.len() >= MIN_DIGITS).then(|| typed.chars().rev().collect()),
        })
    }
}

fn phone_digits(needle: &str) -> Option<String> {
    let mut out = String::new();
    for c in crate::ident::ascii_digits(needle.trim()).chars() {
        match c {
            '0'..='9' => out.push(c),
            '+' | ' ' | '-' => {}
            _ => return None,
        }
    }
    (!out.is_empty()).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::{PhoneNeedle, phone_digits};

    #[test]
    fn phone_needles_accept_any_notation_and_persian_digits() {
        assert_eq!(
            phone_digits("0912 123-4567").as_deref(),
            Some("09121234567")
        );
        assert_eq!(phone_digits("+98912").as_deref(), Some("98912"));
        assert_eq!(
            phone_digits("\u{6f0}\u{6f9}\u{6f1}\u{6f2}").as_deref(),
            Some("0912")
        );
        assert_eq!(phone_digits("ali"), None);
        assert_eq!(phone_digits("a@b.c"), None);
        assert_eq!(phone_digits("+ -"), None);
    }

    #[test]
    fn a_number_is_looked_up_from_both_ends() {
        let n = PhoneNeedle::parse("0912").expect("phone");
        assert_eq!(n.international.as_deref(), Some("+912"));
        assert_eq!(n.national.as_deref(), Some("+98912"));
        assert_eq!(n.ending.as_deref(), Some("2190"));
        for (typed, reversed) in [("0012", "2100"), ("012", "210"), ("0000", "0000")] {
            let n = PhoneNeedle::parse(typed).expect("phone");
            assert_eq!(n.ending.as_deref(), Some(reversed), "{typed}");
            assert_eq!((n.international, n.national), (None, None), "{typed}");
        }
    }

    #[test]
    fn a_few_digits_or_the_country_code_alone_look_nothing_up() {
        let nothing = PhoneNeedle {
            international: None,
            national: None,
            ending: None,
        };
        for short in ["9", "09", "12", "00", "+98"] {
            assert_eq!(PhoneNeedle::parse(short), Some(nothing.clone()), "{short}");
        }
        let n = PhoneNeedle::parse("+989").expect("phone");
        assert_eq!(
            n.international, None,
            "every mobile number starts like this"
        );
        let n = PhoneNeedle::parse("+98912").expect("phone");
        assert_eq!(n.international.as_deref(), Some("+98912"));
    }

    /// Reads the statement itself, so a change of either it or an index is noticed.
    #[tokio::test]
    async fn every_branch_of_the_search_reads_its_index() {
        use kit_db::sqlx::{self, AssertSqlSafe};
        let db = kit_db::testing::TestDb::new(&[&crate::MIGRATIONS]).await;
        let mut tx = db.db().pool().begin().await.expect("tx");
        // Enough rows that the planner has a reason to choose.
        sqlx::raw_sql(
            "INSERT INTO auth.users (id, display_name)
             SELECT gen_random_uuid(), 'name' || n || ' family' || n FROM generate_series(1, 5000) n;
             INSERT INTO auth.identities (id, user_id, kind, value, verified_at)
             SELECT gen_random_uuid(), u.id, k.kind,
                    CASE k.kind WHEN 'email' THEN u.display_name || '@example.com'
                                ELSE '+98912' || lpad((row_number() OVER ())::text, 7, '0') END,
                    now()
               FROM auth.users u, (VALUES ('email'), ('phone')) k (kind);
             ANALYZE auth.users;
             ANALYZE auth.identities;",
        )
        .execute(&mut *tx)
        .await
        .expect("rows");
        let sql = super::MATCHES
            .replace("$1", "'ali'")
            .replace("$2", "'+912000'::text")
            .replace("$3", "'+98912000'::text")
            .replace("$4", "'7654'::text");
        let plan: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!("EXPLAIN {sql}")))
            .fetch_all(&mut *tx)
            .await
            .expect("plan");
        let plan = plan.join("\n");
        for index in [
            "users_name_words",
            "identities_email_words",
            "identities_phone_start",
            "identities_phone_end",
        ] {
            assert!(plan.contains(index), "{index}:\n{plan}");
        }
        assert!(!plan.contains("Seq Scan"), "{plan}");
    }
}
