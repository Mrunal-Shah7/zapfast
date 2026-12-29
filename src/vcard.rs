//! Reads the cards of a shared contact, and writes one to share.

/// A card's text that is longer is not read: anyone can send one.
pub const MAX_CARD_BYTES: usize = 64 * 1024;

/// Fewer digits than this are no telephone number.
const FEWEST_DIGITS: usize = 7;

/// One person of a shared contact.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CardContact {
    /// The name the card shows, or the message's when it has none.
    pub name: String,
    /// The first name from the card's structured `N` property, middle names
    /// included; none when the card has none.
    pub given: Option<String>,
    /// The family name from `N`.
    pub family: Option<String>,
    /// The preferred number first, then the others in the card's order.
    pub numbers: Vec<CardNumber>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CardNumber {
    /// The telephone number as the card writes it.
    pub number: String,
    /// The WhatsApp account behind the number, in digits: the `waid`
    /// parameter WhatsApp adds, or a number written in international form.
    /// A local number without a country code cannot name one.
    pub account: Option<String>,
}

/// The card's text is longer than [`MAX_CARD_BYTES`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CardTooLarge;

/// Every card in `vcard`. One without a name takes `fallback`, and one
/// without a number is kept.
pub fn read(vcard: &str, fallback: &str) -> Result<Vec<CardContact>, CardTooLarge> {
    if vcard.len() > MAX_CARD_BYTES {
        return Err(CardTooLarge);
    }
    Ok(parse(vcard, fallback))
}

/// [`read`] whatever its length.
pub(crate) fn parse(vcard: &str, fallback: &str) -> Vec<CardContact> {
    split_cards(vcard)
        .iter()
        .map(|lines| read_card(lines, fallback))
        .collect()
}

/// A card for `name` with `numbers`, each naming its account when it has one.
pub fn write(name: &str, numbers: &[CardNumber]) -> String {
    let name = escaped(name);
    let mut card = format!("BEGIN:VCARD\r\nVERSION:3.0\r\nN:;{name};;;\r\nFN:{name}\r\n");
    for number in numbers {
        card.push_str("TEL;type=CELL");
        if let Some(account) = &number.account {
            card.push_str(";waid=");
            card.push_str(&digits(account));
        }
        card.push(':');
        card.extend(
            number
                .number
                .chars()
                .filter(|c| c.is_ascii_digit() || matches!(c, '+' | ' ' | '-' | '(' | ')')),
        );
        card.push_str("\r\n");
    }
    card.push_str("END:VCARD");
    card
}

/// The lines of each card, folded ones joined. Text without `BEGIN:VCARD` is
/// one card, and a card that is cut off ends where the next begins.
fn split_cards(vcard: &str) -> Vec<Vec<String>> {
    let mut cards: Vec<Vec<String>> = Vec::new();
    let bare = !vcard
        .lines()
        .any(|line| line.trim_end().eq_ignore_ascii_case("BEGIN:VCARD"));
    let mut open = bare;
    if bare {
        cards.push(Vec::new());
    }
    for line in vcard.lines() {
        let marker = line.trim_end();
        if marker.eq_ignore_ascii_case("BEGIN:VCARD") {
            cards.push(Vec::new());
            open = true;
        } else if marker.eq_ignore_ascii_case("END:VCARD") {
            open = bare;
        } else if open && let Some(card) = cards.last_mut() {
            let line = line.trim_end_matches('\r');
            match card.last_mut() {
                Some(previous) if line.starts_with([' ', '\t']) => {
                    previous.push_str(line.trim_start());
                }
                _ => card.push(line.to_owned()),
            }
        }
    }
    cards
}

fn read_card(lines: &[String], fallback: &str) -> CardContact {
    let mut name = None;
    let mut given = None;
    let mut family = None;
    let mut numbers: Vec<(Option<u8>, CardNumber)> = Vec::new();
    for line in lines {
        let Some((property, value)) = line.split_once(':') else {
            continue;
        };
        let raw_name = property.split(';').next().unwrap_or(property);
        let property_name = raw_name.rsplit('.').next().unwrap_or(raw_name);
        if property_name.eq_ignore_ascii_case("FN") {
            name = joined(&components(value, None));
        } else if property_name.eq_ignore_ascii_case("N") {
            // family;given;additional;prefix;suffix
            let parts = components(value, Some(';'));
            family = joined(parts.get(..1).unwrap_or_default());
            given = joined(parts.get(1..parts.len().min(3)).unwrap_or_default());
        } else if property_name.eq_ignore_ascii_case("TEL") {
            let number = value.trim().to_owned();
            if digits(&number).len() < FEWEST_DIGITS {
                continue;
            }
            let account = tel_account(property, value);
            numbers.push((tel_preference(property), CardNumber { number, account }));
        }
    }
    let preferred = numbers
        .iter()
        .enumerate()
        .filter_map(|(index, (rank, _))| rank.map(|rank| (rank, index)))
        .min();
    if let Some((_, index)) = preferred {
        numbers[..=index].rotate_right(1);
    }
    CardContact {
        name: name.unwrap_or_else(|| fallback.to_owned()),
        given,
        family,
        numbers: numbers.into_iter().map(|(_, number)| number).collect(),
    }
}

/// `value` read back from its escapes, split at unescaped `separator`s.
fn components(value: &str, separator: Option<char>) -> Vec<String> {
    let mut parts = Vec::new();
    let mut part = String::new();
    let mut chars = value.chars();
    while let Some(character) = chars.next() {
        match character {
            '\\' => match chars.next() {
                Some('n' | 'N') => part.push(' '),
                Some(escaped) => part.push(escaped),
                None => {}
            },
            _ if Some(character) == separator => parts.push(std::mem::take(&mut part)),
            _ => part.push(character),
        }
    }
    parts.push(part);
    parts
}

/// The parts that say something, with a space between them.
fn joined(parts: &[String]) -> Option<String> {
    let text = parts
        .iter()
        .map(|part| part.trim())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    (!text.is_empty()).then_some(text)
}

fn escaped(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for character in text.replace("\r\n", "\n").chars() {
        match character {
            '\\' | ',' | ';' => out.extend(['\\', character]),
            '\n' | '\r' => out.push_str("\\n"),
            _ => out.push(character),
        }
    }
    out
}

fn digits(text: &str) -> String {
    text.chars().filter(char::is_ascii_digit).collect()
}

fn tel_preference(property: &str) -> Option<u8> {
    let mut best = None;
    for parameter in property.split(';').skip(1) {
        let (name, value) = parameter.split_once('=').unwrap_or(("TYPE", parameter));
        let value = value.trim_matches('"');
        let rank = if name.eq_ignore_ascii_case("PREF") {
            value
                .parse::<u8>()
                .ok()
                .filter(|rank| (1..=100).contains(rank))
        } else if name.eq_ignore_ascii_case("TYPE")
            && value
                .split(',')
                .any(|value| value.eq_ignore_ascii_case("PREF"))
        {
            Some(1)
        } else {
            None
        };
        if let Some(rank) = rank {
            best = Some(best.map_or(rank, |current: u8| current.min(rank)));
        }
    }
    best
}

fn tel_account(property: &str, value: &str) -> Option<String> {
    let waid = property.split(';').skip(1).find_map(|parameter| {
        let (name, value) = parameter.split_once('=')?;
        name.eq_ignore_ascii_case("WAID").then(|| digits(value))
    });
    waid.or_else(|| value.trim().starts_with('+').then(|| digits(value)))
        .filter(|account| account.len() >= FEWEST_DIGITS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn number(number: &str, account: Option<&str>) -> CardNumber {
        CardNumber {
            number: number.to_owned(),
            account: account.map(str::to_owned),
        }
    }

    fn one(card: &str) -> CardContact {
        let mut cards = read(card, "Fallback").expect("a card of ordinary size");
        assert_eq!(cards.len(), 1, "{cards:?}");
        cards.remove(0)
    }

    #[test]
    fn read_reads_every_card() {
        let cards = read(
            "BEGIN:VCARD\nN:Evans;Mary;Ann;;\nFN:Mary Evans\nTEL:+15550101234\nTEL:0171 1234567\nEND:VCARD\nBEGIN:VCARD\nTEL;waid=15550105678:555 0105678\nEND:VCARD",
            "Two contacts",
        )
        .unwrap();
        assert_eq!(
            cards,
            [
                CardContact {
                    name: "Mary Evans".into(),
                    given: Some("Mary Ann".into()),
                    family: Some("Evans".into()),
                    numbers: vec![
                        number("+15550101234", Some("15550101234")),
                        number("0171 1234567", None),
                    ],
                },
                CardContact {
                    name: "Two contacts".into(),
                    given: None,
                    family: None,
                    numbers: vec![number("555 0105678", Some("15550105678"))],
                },
            ]
        );
        // Text without the card's frame is one card.
        assert_eq!(
            one("FN:Bare\nTEL:+15550101234").numbers,
            [number("+15550101234", Some("15550101234"))]
        );
    }

    #[test]
    fn read_puts_the_preferred_number_first() {
        let numbers: Vec<_> = one(
            "BEGIN:VCARD\nTEL:+1111111\nTEL;PREF=2:+2222222\nTEL;TYPE=CELL,PREF:+3333333\nTEL:+4444444\nEND:VCARD",
        )
        .numbers
        .into_iter()
        .map(|number| number.number)
        .collect();
        assert_eq!(numbers, ["+3333333", "+1111111", "+2222222", "+4444444"]);
    }

    #[test]
    fn read_joins_folded_lines_and_drops_prefixes() {
        let card = one(
            "begin:vcard\r\nitem1.FN:Alice Ex\r\n ample\r\nitem2.tel;type=CELL;waid=1555010\r\n\t1234:+1 (555) 010-1234\r\nend:vcard\r\n",
        );
        assert_eq!(card.name, "Alice Example");
        assert_eq!(
            card.numbers,
            [number("+1 (555) 010-1234", Some("15550101234"))]
        );
    }

    #[test]
    fn read_leaves_out_short_numbers() {
        let card = one("BEGIN:VCARD\nFN:Shop\nTEL:112\nTEL:+15550101234\nEND:VCARD");
        assert_eq!(card.numbers, [number("+15550101234", Some("15550101234"))]);
    }

    #[test]
    fn read_keeps_a_card_with_no_number() {
        let card = one("BEGIN:VCARD\nFN:No phone\nEND:VCARD");
        assert_eq!(card.name, "No phone");
        assert!(card.numbers.is_empty());
    }

    #[test]
    fn read_refuses_a_card_over_64_kb() {
        let card = |length: usize| {
            let frame = "BEGIN:VCARD\nFN:\nEND:VCARD".len();
            format!("BEGIN:VCARD\nFN:{}\nEND:VCARD", "a".repeat(length - frame))
        };
        assert!(read(&card(MAX_CARD_BYTES), "Fallback").is_ok());
        assert_eq!(
            read(&card(MAX_CARD_BYTES + 1), "Fallback"),
            Err(CardTooLarge)
        );
    }

    #[test]
    fn read_survives_cut_and_repeated_cards() {
        // The first is cut in the middle of a line: its numbers stay its own.
        let cards = read(
            "BEGIN:VCARD\nFN:Alice\nTEL:+15550101234\nTEL;wa\nBEGIN:VCARD\nFN:Bob\nTEL:+15550105678\nEND:VCARD\nBEGIN:VCARD\nFN:Bob\nTEL:+15550105678\nEND:VCARD",
            "Fallback",
        )
        .unwrap();
        let read_as: Vec<_> = cards
            .iter()
            .map(|card| (card.name.as_str(), card.numbers.len()))
            .collect();
        assert_eq!(read_as, [("Alice", 1), ("Bob", 1), ("Bob", 1)]);

        for broken in [
            "",
            "BEGIN:VCARD",
            "END:VCARD",
            " \n\t\n:\n;:;",
            "TEL",
            "N:\\",
        ] {
            for card in read(broken, "Fallback").unwrap() {
                assert_eq!(card.name, "Fallback", "{broken:?}");
                assert!(card.numbers.is_empty(), "{broken:?}");
            }
        }
    }

    #[test]
    fn read_unescapes_the_name() {
        let card =
            one("BEGIN:VCARD\nN:O\\;Neil;Ada\\, Jo;;;\nFN:Ada\\, Jo\\nO\\;Neil \\\\\nEND:VCARD");
        assert_eq!(card.name, "Ada, Jo O;Neil \\");
        assert_eq!(card.given.as_deref(), Some("Ada, Jo"));
        assert_eq!(card.family.as_deref(), Some("O;Neil"));
    }

    #[test]
    fn write_escapes_the_name() {
        let card = write("Doe, Jane; \\ \r\nTEL:+15550109999", &[]);
        assert_eq!(
            card,
            "BEGIN:VCARD\r\nVERSION:3.0\r\nN:;Doe\\, Jane\\; \\\\ \\nTEL:+15550109999;;;\r\nFN:Doe\\, Jane\\; \\\\ \\nTEL:+15550109999\r\nEND:VCARD"
        );
        // A name cannot add a number of its own.
        assert!(one(&card).numbers.is_empty());
    }

    #[test]
    fn write_cleans_the_numbers() {
        let card = write(
            "Alice",
            &[
                number("+1 (555) 010-1234\r\nTEL:9", Some("1555;0101234")),
                number("0171/1234567", None),
            ],
        );
        assert!(card.contains("\r\nTEL;type=CELL;waid=15550101234:+1 (555) 010-12349\r\n"));
        assert!(card.contains("\r\nTEL;type=CELL:01711234567\r\n"));
        assert_eq!(card.matches("TEL").count(), 2);
    }

    #[test]
    fn write_then_read_gives_the_same_contact() {
        for name in ["Alice", "Doe, Jane; Jr", "山田 太郎", "back\\slash"] {
            let numbers = [
                number("+55 71 98888-7777", Some("557188887777")),
                number("0171 1234567", None),
            ];
            let card = one(&write(name, &numbers));
            assert_eq!(card.name, name);
            assert_eq!(card.given.as_deref(), Some(name));
            assert_eq!(card.family, None);
            assert_eq!(card.numbers, numbers);
        }
    }
}
