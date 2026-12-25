use super::*;

/// Nested entity seed. Priorities are chosen so declaration order and name order disagree on
/// every adjacent pair, and two rows tie on priority.
pub(super) fn tck_work_items() -> Vec<WorkItem> {
    let item =
        |id, title: &str, done, points, updated_at, priority, reviewer: Option<&str>| WorkItem {
            id,
            title: title.into(),
            done,
            points,
            meta: WorkMeta {
                updated_at,
                priority,
                reviewer: reviewer.map(str::to_owned),
            },
        };
    vec![
        item(1, "rotate keys", false, 5, 100, Priority::Medium, None),
        item(
            2,
            "fix login",
            false,
            8,
            300,
            Priority::Critical,
            Some("ana"),
        ),
        item(3, "update docs", true, 1, 200, Priority::Low, None),
        item(4, "patch cache", false, 3, 150, Priority::High, Some("bo")),
        item(5, "audit logs", true, 13, 250, Priority::Critical, None),
        item(6, "tidy board", false, 2, 50, Priority::Low, Some("ana")),
    ]
}

pub(super) fn tck_readings() -> Vec<Reading> {
    #[allow(clippy::too_many_arguments)]
    let reading = |id,
                   tiny,
                   small,
                   medium,
                   byte,
                   word,
                   hits,
                   offset,
                   grade,
                   mark,
                   digest: &[u8],
                   extra: Option<&[u8]>| Reading {
        id,
        tiny,
        small,
        medium,
        byte,
        word,
        hits,
        offset,
        grade,
        mark,
        digest: digest.to_vec(),
        extra: extra.map(<[u8]>::to_vec),
    };
    vec![
        reading(
            1,
            i8::MIN,
            i16::MIN,
            i32::MIN,
            0,
            0,
            0,
            None,
            'B',
            None,
            b"",
            None,
        ),
        reading(
            2,
            i8::MAX,
            i16::MAX,
            i32::MAX,
            u8::MAX,
            u16::MAX,
            u32::MAX,
            Some(i32::MIN),
            'a',
            Some('x'),
            b"\x00",
            Some(b""),
        ),
        reading(
            3,
            -1,
            -300,
            70_000,
            200,
            40_000,
            3_000_000_000,
            Some(-5),
            '\u{e9}',
            Some('\u{1F600}'),
            b"\x00\xff",
            Some(b"\x01"),
        ),
        reading(
            4,
            0,
            0,
            0,
            1,
            256,
            65_536,
            Some(0),
            'B',
            Some('x'),
            b"\xff",
            None,
        ),
        reading(
            5,
            7,
            1_000,
            -70_000,
            128,
            65_534,
            1,
            Some(i32::MAX),
            '\u{1F600}',
            None,
            b"\x00\xff\x00",
            Some(b"\x00"),
        ),
        reading(
            6,
            -128,
            255,
            1_000,
            255,
            1,
            4_294_967_294,
            None,
            'Z',
            Some('\u{e9}'),
            b"ab",
            Some(b"ab"),
        ),
    ]
}

pub(super) fn tck_measurements() -> Vec<Measurement> {
    let m = |id, ratio, level, drift| Measurement {
        id,
        ratio,
        level,
        drift,
    };
    vec![
        m(1, -2.5, 1.5, None),
        m(2, -0.0, 0.1, Some(2.5)),
        m(3, 0.0, -3.25, Some(-1e300)),
        m(4, 1e-300, f32::MAX, Some(0.0)),
        m(5, 0.1, 0.1, None),
        m(6, 1e300, f32::MIN_POSITIVE, Some(2.5)),
        m(7, 3.0, 1.5, Some(f64::MAX)),
    ]
}

pub(super) fn tck_events() -> Vec<Event> {
    let ms = |millis| Timestamp::from_millis(millis).expect("in range");
    let day = |y, m, d| Date::from_ymd(y, m, d).expect("a real day");
    let event = |id, at, day, token: u128, ended: Option<Timestamp>, parent: Option<u128>| Event {
        id,
        at,
        day,
        token: Uuid::from_u128(token),
        ended,
        parent: parent.map(Uuid::from_u128),
    };
    vec![
        event(1, ms(0), day(1970, 1, 1), 0, None, None),
        event(
            2,
            ms(-86_400_001),
            day(1969, 12, 30),
            u128::MAX,
            Some(ms(-1)),
            Some(0),
        ),
        event(
            3,
            ms(1_700_000_000_123),
            day(2023, 11, 14),
            0x0000_0000_0000_0000_ff00_0000_0000_0000,
            Some(ms(1_700_000_000_124)),
            None,
        ),
        event(
            4,
            ms(1_700_000_000_123),
            day(2024, 2, 29),
            0xff00_0000_0000_0000_0000_0000_0000_0000,
            None,
            Some(u128::MAX),
        ),
        event(
            5,
            ms(253_402_300_799_999),
            day(9999, 12, 31),
            0x0123_4567_89ab_cdef_0123_4567_89ab_cdef,
            Some(ms(0)),
            Some(1),
        ),
        event(
            6,
            ms(-62_135_596_800_000),
            day(1, 1, 1),
            1,
            Some(ms(-62_135_596_800_000)),
            None,
        ),
    ]
}

pub(super) fn dec(s: &str) -> Decimal {
    s.parse().expect("valid TCK Decimal literal")
}

/// Orders covering negative/zero/positive decimals, trailing-zero equivalence (`"0.080"` == `"0.08"`),
/// high scales up to 18, and nullable `Option<Decimal>` credits.
pub(super) fn tck_decimal_orders() -> Vec<LedgerOrder> {
    let order = |id,
                 tenant_id,
                 region: &str,
                 customer: &str,
                 tier,
                 tax_rate: &str,
                 credit: Option<&str>| {
        LedgerOrder {
            id,
            tenant_id,
            region: region.into(),
            customer: customer.into(),
            tier,
            tax_rate: dec(tax_rate),
            credit: credit.map(dec),
        }
    };
    vec![
        order(1, 7, "NA", "Acme", Tier::Vip, "0.08", None),
        order(2, 7, "NA", "Beta", Tier::Standard, "0.080", Some("5.00")),
        order(
            3,
            7,
            "EU",
            "Cara",
            Tier::Vip,
            "0.123456789012345678",
            Some("-2.25"),
        ),
        order(4, 7, "APAC", "Delta", Tier::Clearance, "0", Some("0.00")),
        order(5, 7, "EU", "Echo", Tier::Standard, "-0.05", Some("12.50")),
        order(6, 7, "NA", "Foxtrot", Tier::Clearance, "0.000125", None),
    ]
}

/// Lines covering lexical-vs-numeric order (`"-10.5"`, `"-2.25"`, `"-1.5"`, `"0"`, `"1.05"`, `"2.0"`, `"10.0"`),
/// trailing-zero normalization (`"12.50"` == `"12.5"`), exact base-10 addition (`0.1 + 0.2 == 0.3`),
/// and scales `0..=18`.
pub(super) fn tck_decimal_lines() -> Vec<LedgerLine> {
    let line =
        |id, order_id, line_no, sku: &str, qty: &str, unit_price: &str, rebate: Option<&str>| {
            LedgerLine {
                id,
                order_id,
                line_no,
                sku: sku.into(),
                qty: dec(qty),
                unit_price: dec(unit_price),
                rebate: rebate.map(dec),
            }
        };
    vec![
        line(1, 1, 1, "ADJ-NEG10", "1", "-10.5", None),
        line(2, 1, 2, "ADJ-NEG2", "2", "-2.25", Some("0.50")),
        line(3, 1, 3, "ADJ-NEG1", "1", "-1.5", None),
        line(4, 2, 1, "FREE-0", "3", "0.00", Some("0")),
        line(5, 2, 2, "EXACT-01", "10", "0.1", Some("0.2")),
        line(6, 3, 1, "ITEM-105", "3", "1.05", Some("0.15")),
        line(7, 3, 2, "ITEM-2", "4", "2.0", None),
        line(8, 4, 1, "ITEM-10", "2.00", "10.0", Some("2.5")),
        line(9, 5, 1, "ITEM-125", "1.00", "12.50", Some("0.25")),
        line(
            10,
            6,
            1,
            "PREC-18",
            "2",
            "0.123456789012345678",
            Some("0.000000005"),
        ),
    ]
}

pub(super) fn tck_join_orders() -> Vec<LedgerOrder> {
    let order = |id,
                 tenant_id,
                 region: &str,
                 customer: &str,
                 tier,
                 tax_rate: &str,
                 credit: Option<&str>| {
        LedgerOrder {
            id,
            tenant_id,
            region: region.into(),
            customer: customer.into(),
            tier,
            tax_rate: dec(tax_rate),
            credit: credit.map(dec),
        }
    };
    vec![
        order(1, 7, "NA", "Acme", Tier::Vip, "0.08", None),
        order(2, 7, "NA", "Beta", Tier::Standard, "0.08", Some("5.00")),
        order(3, 7, "EU", "Cara", Tier::Vip, "0.20", None),
        order(4, 7, "NA", "Delta", Tier::Clearance, "0.05", Some("10.00")),
        order(5, 9, "EU", "OtherTenant", Tier::Vip, "0.20", None),
        order(6, 7, "APAC", "Echo", Tier::Standard, "0.10", None),
    ]
}

pub(super) fn tck_join_lines() -> Vec<LedgerLine> {
    let line =
        |id, order_id, line_no, sku: &str, qty: &str, unit_price: &str, rebate: Option<&str>| {
            LedgerLine {
                id,
                order_id,
                line_no,
                sku: sku.into(),
                qty: dec(qty),
                unit_price: dec(unit_price),
                rebate: rebate.map(dec),
            }
        };
    vec![
        line(10, 1, 1, "GPU-1", "2", "199.95", None),
        line(11, 1, 2, "NIC-1", "1", "50.10", Some("5.00")),
        line(12, 3, 1, "GPU-1", "3", "100.00", None),
        line(13, 4, 1, "SSD-1", "4", "25.00", None),
        line(14, 4, 3, "RAM-1", "2", "75.50", Some("10.00")),
        line(15, 5, 1, "GPU-1", "10", "199.95", None),
        line(16, 5, 2, "NIC-1", "5", "50.10", None),
        line(17, 999, 1, "ORPHAN", "1", "999.00", None),
        line(18, 6, 1, "CPU-1", "1", "300.00", None),
        line(19, 6, 2, "CPU-2", "2", "150.00", Some("1.00")),
        line(20, 3, 0, "PRE-0", "1", "50.00", None),
    ]
}

pub(super) fn tck_seed_dataset() -> Vec<Product> {
    vec![
        Product {
            id: 1,
            tenant_id: 42,
            name: "RTX 3060 Ti".into(),
            category: "GPU".into(),
            available: true,
            featured: false,
            adult_only: false,
            tier: Tier::Vip,
            price: 400,
            discount: None,
            tag: None,
        },
        Product {
            id: 2,
            tenant_id: 42,
            name: "Café 🦀".into(),
            category: "GPU".into(), // UTF-8: 10 bytes, 6 chars
            available: true,
            featured: true,
            adult_only: false,
            tier: Tier::Vip,
            price: 950,
            discount: Some(100),
            tag: Some("FLAGSHIP".into()),
        },
        Product {
            id: 3,
            tenant_id: 42,
            name: "Internal Board".into(),
            category: "GPU".into(),
            available: true,
            featured: false,
            adult_only: false,
            tier: Tier::Standard,
            price: 400,
            discount: Some(0),
            tag: Some("INTERNAL".into()),
        },
        Product {
            id: 4,
            tenant_id: 42,
            name: "RTX 3050".into(),
            category: "GPU".into(),
            available: true,
            featured: false,
            adult_only: false,
            tier: Tier::Clearance,
            price: 300,
            discount: Some(10),
            tag: None,
        },
        Product {
            id: 5,
            tenant_id: 42,
            name: "Archived Node".into(),
            category: "Node".into(),
            available: false,
            featured: false,
            adult_only: false,
            tier: Tier::Clearance,
            price: 80,
            discount: None,
            tag: None,
        },
    ]
}
