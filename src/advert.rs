//! Zero-dependency BLE legacy AD structure walker and Hackstage v2 parser.

pub type Tag = [u8; 8];

const AD_TYPE_MANUFACTURER: u8 = 0xFF;
const COMPANY_ID_LE: [u8; 2] = 0xFFFFu16.to_le_bytes();
const VERSION: u8 = 0x02;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Advert {
    pub tag: Tag,
    pub sealed_battery: u8,
}

/// Walks length-prefixed BLE AD structures and returns the Hackstage v2 fields if present.
/// Stops at length 0 or any truncated structure, matching FIRMWARE.md.
pub fn parse(data: &[u8]) -> Option<Advert> {
    let mut rest = data;
    while let Some((&len, after_len)) = rest.split_first() {
        let len = usize::from(len);
        if len == 0 || len > after_len.len() {
            return None;
        }
        let (ad, next) = after_len.split_at(len);
        if let Some(advert) = parse_ad(ad) {
            return Some(advert);
        }
        rest = next;
    }
    None
}

fn parse_ad(ad: &[u8]) -> Option<Advert> {
    let payload: [u8; 15] = ad.try_into().ok()?;
    let [
        AD_TYPE_MANUFACTURER,
        c0,
        c1,
        b'H',
        b'S',
        VERSION,
        t0,
        t1,
        t2,
        t3,
        t4,
        t5,
        t6,
        t7,
        sealed_battery,
    ] = payload
    else {
        return None;
    };
    if [c0, c1] != COMPANY_ID_LE {
        return None;
    }
    Some(Advert { tag: [t0, t1, t2, t3, t4, t5, t6, t7], sealed_battery })
}

pub fn self_check() {
    let spec_example = [
        0x02, 0x01, 0x06, 0x0F, 0xFF, 0xFF, 0xFF, 0x48, 0x53, 0x02, 0x8F, 0x1E, 0x5C, 0xA5, 0xEF,
        0x4F, 0x23, 0x11, 0x66,
    ];
    let expected = Advert {
        tag: [0x8F, 0x1E, 0x5C, 0xA5, 0xEF, 0x4F, 0x23, 0x11],
        sealed_battery: 0x66,
    };
    assert_eq!(parse(&spec_example), Some(expected));
    assert_eq!(parse(&spec_example[3..]), Some(expected));

    // Flags moved after manufacturer data must still parse.
    let mut reordered = [0u8; 19];
    reordered[..16].copy_from_slice(&spec_example[3..]);
    reordered[16..].copy_from_slice(&spec_example[..3]);
    assert_eq!(parse(&reordered), Some(expected));

    let mut wrong_version = spec_example;
    wrong_version[9] = 0x01;
    assert_eq!(parse(&wrong_version), None);

    let mut wrong_company = spec_example;
    wrong_company[5] = 0x4C;
    assert_eq!(parse(&wrong_company), None);

    let mut wrong_magic = spec_example;
    wrong_magic[8] = b'X';
    assert_eq!(parse(&wrong_magic), None);

    let ibeacon = [0x02, 0x01, 0x06, 0x04, 0xFF, 0x4C, 0x00, 0x02];
    assert_eq!(parse(&ibeacon), None);

    let length_past_end = [0x02, 0x01, 0x06, 0x1F, 0xFF, 0xFF, 0xFF, 0x48];
    assert_eq!(parse(&length_past_end), None);

    // Zero length terminates the AD walk per BLE spec.
    let zero_before = [
        0x00, 0x0F, 0xFF, 0xFF, 0xFF, 0x48, 0x53, 0x02, 0x8F, 0x1E, 0x5C, 0xA5, 0xEF, 0x4F, 0x23,
        0x11, 0x66,
    ];
    assert_eq!(parse(&zero_before), None);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn self_check_passes() {
        self_check();
    }

    #[test]
    fn first_boot_vector_matches_spec() {
        let first_boot = [
            0x02, 0x01, 0x06, 0x0F, 0xFF, 0xFF, 0xFF, 0x48, 0x53, 0x02, 0xE5, 0xDE, 0xA7, 0x94,
            0x51, 0xBF, 0x89, 0xCB, 0x68,
        ];
        assert_eq!(
            parse(&first_boot),
            Some(Advert {
                tag: [0xE5, 0xDE, 0xA7, 0x94, 0x51, 0xBF, 0x89, 0xCB],
                sealed_battery: 0x68,
            })
        );
    }
}
