//! Cursor tokens written by hand. A client holds a cursor as opaque text and can send back any
//! text at all, so the tokens here are written in the layout `linqr::seek` gives them and then
//! bent: other values, other types, other lengths, other bytes.

use super::model::{COLS, Cell, DEC_SCALE, GEMS, Kind, arb_cell};
use super::requests::{BASE64_URL, base64};
use linqr::Decimal;
use proptest::prelude::*;
use proptest::sample::Index;

/// One key value inside a token.
#[derive(Clone, Debug)]
pub enum Tok {
    Null,
    Bool(u8),
    I64(i64),
    U64(u64),
    Str(Vec<u8>),
    Sym(u16, Vec<u8>),
    Bytes(Vec<u8>),
    F64(u64),
    Time(i64),
    Date(i32),
    Uuid(u128),
    Dec([u8; 24]),
    /// Any tag byte followed by any payload.
    Tagged(u8, Vec<u8>),
}

impl Tok {
    fn write(&self, out: &mut Vec<u8>) {
        let sized = |out: &mut Vec<u8>, bytes: &[u8]| {
            out.extend((bytes.len() as u32).to_be_bytes());
            out.extend(bytes);
        };
        match self {
            Tok::Null => out.push(0),
            Tok::Bool(b) => out.extend([1, *b]),
            Tok::I64(n) => {
                out.push(2);
                out.extend(n.to_be_bytes());
            }
            Tok::U64(n) => {
                out.push(3);
                out.extend(n.to_be_bytes());
            }
            Tok::Str(s) => {
                out.push(4);
                sized(out, s);
            }
            Tok::Sym(ord, name) => {
                out.push(5);
                out.extend(ord.to_be_bytes());
                sized(out, name);
            }
            Tok::Bytes(b) => {
                out.push(6);
                sized(out, b);
            }
            Tok::F64(bits) => {
                out.push(7);
                out.extend(bits.to_be_bytes());
            }
            Tok::Time(t) => {
                out.push(8);
                out.extend(t.to_be_bytes());
            }
            Tok::Date(d) => {
                out.push(9);
                out.extend(d.to_be_bytes());
            }
            Tok::Uuid(u) => {
                out.push(10);
                out.extend(u.to_be_bytes());
            }
            Tok::Dec(bytes) => {
                out.push(11);
                out.extend(bytes);
            }
            Tok::Tagged(tag, payload) => {
                out.push(*tag);
                out.extend(payload);
            }
        }
    }
}

/// The bytes of a token: a two-byte header, a key count, the keys and whatever follows.
pub fn token_bytes(header: [u8; 2], count: u8, keys: &[Tok], tail: &[u8]) -> Vec<u8> {
    let mut bytes = vec![header[0], header[1], count];
    keys.iter().for_each(|key| key.write(&mut bytes));
    bytes.extend(tail);
    bytes
}

pub const HEADER: [u8; 2] = [b'L', 1];

pub fn token_text(bytes: &[u8]) -> String {
    base64(bytes, BASE64_URL, false)
}

/// The token a page would mint for these key values.
pub fn minted(keys: &[Tok]) -> String {
    token_text(&token_bytes(HEADER, keys.len() as u8, keys, &[]))
}

/// The key a page writes for a value of a column. Only a 64-bit unsigned column is unsigned in
/// a token; every narrower integer is held as a signed one.
pub fn tok(kind: Kind, cell: &Cell) -> Tok {
    match (kind, cell) {
        (_, Cell::Null) => Tok::Null,
        (Kind::U64, Cell::Int(n)) => Tok::U64(*n as u64),
        (_, Cell::Int(n)) => Tok::I64(*n as i64),
        // A token holds one zero.
        (_, Cell::Real(f)) => Tok::F64(if *f == 0.0 { 0 } else { f.to_bits() }),
        (_, Cell::Bool(b)) => Tok::Bool((*b).into()),
        (_, Cell::Text(s)) => Tok::Str(s.clone().into_bytes()),
        (_, Cell::Gem(i)) => Tok::Sym(*i as u16, GEMS[*i].as_bytes().to_vec()),
        (_, Cell::Bytes(b)) => Tok::Bytes(b.clone()),
        (_, Cell::Date(d)) => Tok::Date(*d),
        (_, Cell::Time(t)) => Tok::Time(*t),
        (_, Cell::Uuid(u)) => Tok::Uuid(*u),
        (_, Cell::Dec(d)) => Tok::Dec(
            Decimal::try_new(*d, DEC_SCALE)
                .expect("a model decimal")
                .to_ordered_bytes(),
        ),
    }
}

/// A value a key column can hold, absent included where the column allows it.
pub fn arb_key_cell(col: usize) -> BoxedStrategy<Cell> {
    if COLS[col].nullable {
        prop_oneof![1 => Just(Cell::Null), 4 => arb_cell(COLS[col].kind)].boxed()
    } else {
        arb_cell(COLS[col].kind)
    }
}

/// Key values of the right types that no row need hold.
pub fn arb_position(keys: &[(usize, bool)]) -> BoxedStrategy<Vec<Cell>> {
    keys.iter()
        .map(|&(col, _)| arb_key_cell(col))
        .collect::<Vec<_>>()
        .boxed()
}

fn arb_any_tok() -> BoxedStrategy<Tok> {
    let bytes = || prop::collection::vec(any::<u8>(), 0..12);
    prop_oneof![
        Just(Tok::Null),
        any::<u8>().prop_map(Tok::Bool),
        any::<i64>().prop_map(Tok::I64),
        any::<u64>().prop_map(Tok::U64),
        bytes().prop_map(Tok::Str),
        (any::<u16>(), bytes()).prop_map(|(ord, name)| Tok::Sym(ord, name)),
        (0u16..4, 0usize..4).prop_map(|(ord, name)| Tok::Sym(ord, GEMS[name].as_bytes().to_vec())),
        bytes().prop_map(Tok::Bytes),
        prop_oneof![
            any::<u64>(),
            Just(f64::NAN.to_bits()),
            Just(f64::INFINITY.to_bits()),
            Just((-0.0f64).to_bits())
        ]
        .prop_map(Tok::F64),
        any::<i64>().prop_map(Tok::Time),
        any::<i32>().prop_map(Tok::Date),
        any::<u128>().prop_map(Tok::Uuid),
        any::<[u8; 24]>().prop_map(Tok::Dec),
        (any::<u8>(), bytes()).prop_map(|(tag, payload)| Tok::Tagged(tag, payload)),
        // A length that claims more than the token holds, up to the whole address space.
        (4u8..7, any::<u32>(), bytes()).prop_map(|(tag, len, payload)| {
            Tok::Tagged(tag, len.to_be_bytes().into_iter().chain(payload).collect())
        }),
    ]
    .boxed()
}

/// How a well-formed token is bent.
#[derive(Clone, Debug)]
pub enum Bend {
    /// Another value, of any type, in place of one key.
    Swap(Index, Tok),
    /// Another value of the same type in place of one key, in or out of the column's range.
    Revalue(Index, u64, Vec<u8>),
    /// A key count that disagrees with the keys.
    Count(u8),
    Header(u8, u8),
    Tail(Vec<u8>),
    DropKey(Index),
    AddKey(Tok),
    /// The text cut short.
    Cut(Index),
    /// One character of the text replaced.
    Smudge(Index, char),
    /// Text appended after the token.
    Append(String),
}

pub fn arb_bend() -> BoxedStrategy<Bend> {
    prop_oneof![
        6 => (any::<Index>(), arb_any_tok()).prop_map(|(at, tok)| Bend::Swap(at, tok)),
        6 => (any::<Index>(), prop_oneof![any::<u64>(), 0u64..70_000, Just(u64::MAX)], prop::collection::vec(any::<u8>(), 0..6))
            .prop_map(|(at, number, bytes)| Bend::Revalue(at, number, bytes)),
        1 => any::<u8>().prop_map(Bend::Count),
        1 => (any::<u8>(), any::<u8>()).prop_map(|(magic, version)| Bend::Header(magic, version)),
        1 => prop::collection::vec(any::<u8>(), 1..6).prop_map(Bend::Tail),
        1 => any::<Index>().prop_map(Bend::DropKey),
        1 => arb_any_tok().prop_map(Bend::AddKey),
        2 => any::<Index>().prop_map(Bend::Cut),
        2 => (any::<Index>(), prop::sample::select(vec!['A', '_', '-', '=', '+', '/', ' ', '\0', '\u{e9}', '.'])).prop_map(|(at, c)| Bend::Smudge(at, c)),
        1 => prop::sample::select(vec!["=", "==", " ", "\n", "A", "AA", "AAA", "AAAA", "\u{1f600}"]).prop_map(|s| Bend::Append(s.to_owned())),
    ]
    .boxed()
}

impl Bend {
    /// The bent form of the token that holds `keys`.
    pub fn apply(&self, keys: &[Tok]) -> String {
        let mut keys = keys.to_vec();
        let mut header = HEADER;
        let mut count = None;
        let mut tail = Vec::new();
        match self {
            Bend::Swap(at, tok) if !keys.is_empty() => {
                let slot = at.index(keys.len());
                keys[slot] = tok.clone();
            }
            Bend::Swap(_, tok) | Bend::AddKey(tok) => keys.push(tok.clone()),
            Bend::Revalue(at, number, bytes) if !keys.is_empty() => {
                let slot = at.index(keys.len());
                let text = || String::from_utf8_lossy(bytes).into_owned().into_bytes();
                keys[slot] = match &keys[slot] {
                    Tok::Bool(_) => Tok::Bool((*number % 2) as u8),
                    Tok::I64(_) => Tok::I64(if bytes.len() % 2 == 0 {
                        *number as i64
                    } else {
                        (*number as i64).wrapping_neg()
                    }),
                    Tok::U64(_) => Tok::U64(*number),
                    Tok::Str(_) => Tok::Str(text()),
                    Tok::Sym(..) if bytes.len() % 2 == 0 => Tok::Sym(
                        (*number % 6) as u16,
                        GEMS[bytes.len() % 4].as_bytes().to_vec(),
                    ),
                    Tok::Sym(ordinal, _) => Tok::Sym(*ordinal, text()),
                    Tok::Bytes(_) => Tok::Bytes(bytes.clone()),
                    Tok::F64(_) => Tok::F64(*number),
                    Tok::Time(_) => Tok::Time(*number as i64),
                    Tok::Date(_) => Tok::Date(*number as i32),
                    Tok::Uuid(_) => Tok::Uuid(u128::from(*number) << (bytes.len() * 8)),
                    Tok::Dec(_) => Tok::Dec(
                        Decimal::new(*number as i64, (bytes.len() % 7) as u8).to_ordered_bytes(),
                    ),
                    other => other.clone(),
                };
            }
            Bend::Revalue(..) => {}
            Bend::Count(n) => count = Some(*n),
            Bend::Header(magic, version) => header = [*magic, *version],
            Bend::Tail(bytes) => tail = bytes.clone(),
            Bend::DropKey(at) if !keys.is_empty() => drop(keys.remove(at.index(keys.len()))),
            Bend::DropKey(_) | Bend::Cut(_) | Bend::Smudge(..) | Bend::Append(_) => {}
        }
        let text = token_text(&token_bytes(
            header,
            count.unwrap_or(keys.len() as u8),
            &keys,
            &tail,
        ));
        match self {
            Bend::Cut(at) => text[..at.index(text.len().max(1)).min(text.len())].to_owned(),
            Bend::Smudge(at, c) if !text.is_empty() => {
                let slot = at.index(text.len());
                format!("{}{c}{}", &text[..slot], &text[slot + 1..])
            }
            Bend::Append(more) => text + more,
            _ => text,
        }
    }
}

/// Text that was never a token.
pub fn arb_stray_cursor() -> BoxedStrategy<String> {
    prop_oneof![
        3 => any::<String>(),
        2 => prop::sample::select(vec!["", " ", "\0", "v1:1:u64=1", "broken", "null", "TAEA", "TAE", "TA", "T", "TAEB", "TAEg", "TAH_", "\u{1f600}"]).prop_map(str::to_owned),
        3 => prop::collection::vec(any::<u8>(), 0..40).prop_map(|bytes| token_text(&bytes)),
        2 => prop::collection::vec(arb_any_tok(), 0..5).prop_map(|keys| minted(&keys)),
        1 => (33usize..40).prop_map(|n| minted(&vec![Tok::Null; n])),
        1 => (65_530usize..65_545).prop_map(|n| minted(&[Tok::Str(vec![b'a'; n])])),
    ]
    .boxed()
}
