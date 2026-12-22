//! Identifier normalization (pure, no I/O).

/// A sign-in identifier after normalization.
/// `Debug` shows it masked.
#[derive(Clone, PartialEq, Eq)]
pub enum Identifier {
    /// Iranian mobile in E.164 form, e.g. `+989121234567`.
    Phone(String),
    /// Lower-cased e-mail address.
    Email(String),
}

impl std::fmt::Debug for Identifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}({})", self.kind(), self.masked())
    }
}

impl Identifier {
    /// The identity kind as stored: `phone` or `email`.
    pub fn kind(&self) -> &'static str {
        match self {
            Identifier::Phone(_) => "phone",
            Identifier::Email(_) => "email",
        }
    }

    /// The normalized number or address, in clear: keep it out of logs.
    pub fn value(&self) -> &str {
        match self {
            Identifier::Phone(v) | Identifier::Email(v) => v,
        }
    }

    /// The OTP channel that reaches this identifier: `sms` or `email`, matched against
    /// [`AuthConfig::otp_channels`](crate::AuthConfig::otp_channels).
    pub fn channel(&self) -> &'static str {
        match self {
            Identifier::Phone(_) => "sms",
            Identifier::Email(_) => "email",
        }
    }

    /// Masked form for display (`0912***4567`, `a***@example.com`).
    pub fn masked(&self) -> String {
        match self {
            Identifier::Phone(v) => {
                let local = format!("0{}", v.trim_start_matches("+98"));
                // `Phone` can be built from any text; one too short to mask is hidden whole.
                match (
                    local.get(..4),
                    local.len().checked_sub(4).and_then(|i| local.get(i..)),
                ) {
                    (Some(head), Some(tail)) if local.len() > 8 => format!("{head}***{tail}"),
                    _ => "***".into(),
                }
            }
            Identifier::Email(v) => match v.split_once('@') {
                Some((user, domain)) => {
                    let first: String = user.chars().take(1).collect();
                    format!("{first}***@{domain}")
                }
                None => "***".into(),
            },
        }
    }
}

/// Maps Persian (U+06F0..) and Arabic-Indic (U+0660..) digits to ASCII.
pub(crate) fn ascii_digits(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '\u{06F0}'..='\u{06F9}' => char::from(b'0' + (c as u32 - 0x06F0) as u8),
            '\u{0660}'..='\u{0669}' => char::from(b'0' + (c as u32 - 0x0660) as u8),
            _ => c,
        })
        .collect()
}

/// Normalizes an Iranian mobile number: accepts `09..`, `9..`, `+989..`, `00989..`, `989..` with
/// spaces, dashes and Persian/Arabic digits.
pub fn normalize_phone(raw: &str) -> Option<String> {
    let s: String = ascii_digits(raw)
        .chars()
        .filter(|c| !matches!(c, ' ' | '-' | '(' | ')' | '\u{200c}'))
        .collect();
    let digits = if let Some(rest) = s.strip_prefix('+') {
        rest.to_string()
    } else if let Some(rest) = s.strip_prefix("00") {
        rest.to_string()
    } else {
        s
    };
    if !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let national = if let Some(rest) = digits.strip_prefix("98") {
        rest
    } else if let Some(rest) = digits.strip_prefix('0') {
        rest
    } else {
        &digits
    };
    (national.len() == 10 && national.starts_with('9')).then(|| format!("+98{national}"))
}

/// Normalizes an e-mail address (trim, lower-case, one `@`, a dot in the domain).
pub fn normalize_email(raw: &str) -> Option<String> {
    let s = raw.trim().to_lowercase();
    let (user, domain) = s.split_once('@')?;
    let ok = !user.is_empty()
        && user.len() <= 64
        && s.len() <= 254
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && !domain.contains('@')
        // `name<a@b.c>` and lists are for mail headers, not addresses.
        && !s
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || "<>\"(),;:\\[]".contains(c));
    ok.then_some(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phones() {
        for raw in [
            "09121234567",
            "9121234567",
            "+98 912 123 4567",
            "0098-912-123-4567",
            "۰۹۱۲۱۲۳۴۵۶۷",
            "٠٩١٢١٢٣٤٥٦٧",
        ] {
            assert_eq!(
                normalize_phone(raw).as_deref(),
                Some("+989121234567"),
                "{raw}"
            );
        }
        for raw in ["0212345678", "+1 555 123 4567", "0912abc4567", ""] {
            assert_eq!(normalize_phone(raw), None, "{raw}");
        }
        assert_eq!(
            Identifier::Phone("+989121234567".into()).masked(),
            "0912***4567"
        );
    }

    #[test]
    fn emails() {
        assert_eq!(
            normalize_email("  Ali@Example.COM ").as_deref(),
            Some("ali@example.com")
        );
        for raw in [
            "no-at",
            "a@b",
            "a@@b.com",
            "@b.com",
            "a b@c.com",
            "x<a@b.com>",
            "a,b@c.com",
            "\"a\"@b.com",
        ] {
            assert_eq!(normalize_email(raw), None, "{raw}");
        }
    }
}

#[cfg(test)]
mod masked_tests {
    use super::Identifier;

    #[test]
    fn masking_never_panics() {
        let m = |v: &str| Identifier::Phone(v.into()).masked();
        assert_eq!(m("+989121234567"), "0912***4567");
        for odd in [
            "",
            "1",
            "1234567",
            "\u{06F1}\u{06F2}\u{06F3}\u{06F4}\u{06F5}",
        ] {
            assert_eq!(m(odd), "***", "{odd:?}");
        }
    }
}
