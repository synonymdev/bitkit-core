use crate::DecodingError;

/// Parses a BIP 321 amount into satoshis.
///
/// BIP 321 allows only decimal BTC: digits, optionally followed by a period and digits
/// (`*digit [ "." *digit ]`). Units, commas, signs and exponents are invalid, and so are
/// an empty amount and a lone period, which the grammar matches but which state no amount.
/// The BIP puts no limit on fraction digits; this rejects digits below one satoshi,
/// because an on-chain payment cannot carry them.
pub fn parse_amount_as_satoshis(amount: &str) -> Result<u64, DecodingError> {
    parse_btc_amount(amount, 8)
}

/// Parses a BIP 321 amount into millisatoshis, the precision of a Lightning invoice.
/// Digits below one millisatoshi are invalid.
pub fn parse_amount_as_millisatoshis(amount: &str) -> Result<u64, DecodingError> {
    parse_btc_amount(amount, 11)
}

/// Parses decimal BTC into units of `10^-unit_digits` BTC, rejecting non-zero digits below one unit.
fn parse_btc_amount(amount: &str, unit_digits: usize) -> Result<u64, DecodingError> {
    let (whole, fraction) = amount.split_once('.').unwrap_or((amount, ""));
    let is_digits = |part: &str| part.bytes().all(|byte| byte.is_ascii_digit());
    if (whole.is_empty() && fraction.is_empty()) || !is_digits(whole) || !is_digits(fraction) {
        return Err(DecodingError::InvalidAmount);
    }
    let (unit_part, below_a_unit) = fraction.split_at(fraction.len().min(unit_digits));
    if below_a_unit.bytes().any(|byte| byte != b'0') {
        return Err(DecodingError::InvalidAmount);
    }

    let whole: u64 = if whole.is_empty() {
        0
    } else {
        whole.parse().map_err(|_| DecodingError::InvalidAmount)?
    };
    let units: u64 = format!("{unit_part:0<unit_digits$}")
        .parse()
        .map_err(|_| DecodingError::InvalidAmount)?;
    whole
        .checked_mul(10u64.pow(unit_digits as u32))
        .and_then(|btc| btc.checked_add(units))
        .ok_or(DecodingError::InvalidAmount)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bip321_amounts_parse_exactly() {
        for (amount, sats) in [
            ("50", 5_000_000_000),
            ("50.00", 5_000_000_000),
            ("20.3", 2_030_000_000),
            ("0.0000799", 7_990),
            ("0.00000001", 1),
            ("0.000000010", 1),
            (".5", 50_000_000),
            ("5.", 500_000_000),
            ("0.1", 10_000_000),
        ] {
            assert_eq!(
                parse_amount_as_satoshis(amount).ok(),
                Some(sats),
                "{amount}"
            );
        }
    }

    /// Writes `units` of `10^-unit_digits` BTC as decimal BTC, with every fraction digit or with
    /// trailing zeros trimmed.
    fn btc(units: u64, unit_digits: u32, trim: bool) -> String {
        let per_btc = 10u64.pow(unit_digits);
        let fraction = format!("{:0width$}", units % per_btc, width = unit_digits as usize);
        let fraction = if trim {
            fraction.trim_end_matches('0')
        } else {
            &fraction
        };
        match fraction {
            "" => (units / per_btc).to_string(),
            fraction => format!("{}.{fraction}", units / per_btc),
        }
    }

    /// Round-trips edge values and 20,000 values spread over the `u64` range, in both decimal forms.
    fn assert_round_trips(unit_digits: u32, parse: fn(&str) -> Result<u64, DecodingError>) {
        let per_btc = 10u64.pow(unit_digits);
        let mut values = vec![
            0,
            1,
            per_btc - 1,
            per_btc,
            per_btc + 1,
            u64::MAX - 1,
            u64::MAX,
        ];
        // A fixed linear congruential sequence spreads samples over the whole u64 range.
        let mut state: u64 = 0x2545_f491_4f6c_dd1d;
        for _ in 0..20_000 {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            values.push(state >> (state % 64));
        }
        for units in values {
            for trim in [false, true] {
                let amount = btc(units, unit_digits, trim);
                assert_eq!(parse(&amount).ok(), Some(units), "{amount}");
            }
        }
    }

    #[test]
    fn every_satoshi_amount_round_trips() {
        assert_round_trips(8, parse_amount_as_satoshis);
        assert_eq!(btc(u64::MAX, 8, false), "184467440737.09551615");
        assert!(parse_amount_as_satoshis("184467440737.09551616").is_err());
        assert!(parse_amount_as_satoshis("184467440738").is_err());
    }

    #[test]
    fn every_millisatoshi_amount_round_trips() {
        assert_round_trips(11, parse_amount_as_millisatoshis);
        assert_eq!(btc(u64::MAX, 11, false), "184467440.73709551615");
        assert!(parse_amount_as_millisatoshis("184467440.73709551616").is_err());
        assert!(parse_amount_as_millisatoshis("184467441").is_err());
    }

    #[test]
    fn millisatoshi_amounts_parse_exactly() {
        for (amount, msat) in [
            ("0.000420005", 42_000_500),
            ("0.00042", 42_000_000),
            ("0.00000000001", 1),
            ("0.000000000010", 1),
            ("1", 100_000_000_000),
            ("184467440.73709551615", u64::MAX),
        ] {
            assert_eq!(
                parse_amount_as_millisatoshis(amount).ok(),
                Some(msat),
                "{amount}"
            );
        }
        for amount in ["0.000000000015", "184467440.73709551616", "1e3"] {
            assert!(parse_amount_as_millisatoshis(amount).is_err(), "{amount}");
        }
    }

    #[test]
    fn amounts_outside_the_bip321_grammar_are_invalid() {
        for amount in [
            "0.0000799BTC",
            "0.0000799,50",
            "50,000.00",
            "1e3",
            "-1",
            "+1",
            " 1",
            "inf",
            "NaN",
            "0.000000015",
            "1.2.3",
            "184467440738",
        ] {
            assert!(
                matches!(
                    parse_amount_as_satoshis(amount),
                    Err(DecodingError::InvalidAmount)
                ),
                "{amount}"
            );
        }
    }

    /// BIP 321's `*digit [ "." *digit ]` matches an empty amount and a lone period, but neither states one.
    #[test]
    fn empty_amounts_in_the_bip321_grammar_are_invalid() {
        for amount in ["", "."] {
            for parse in [parse_amount_as_satoshis, parse_amount_as_millisatoshis] {
                assert!(
                    matches!(parse(amount), Err(DecodingError::InvalidAmount)),
                    "{amount:?}"
                );
            }
        }
    }
}
