use trouble_host::prelude::AdStructure;

pub type Tag = [u8; 8];

const COMPANY_ID: u16 = 0xFFFF;
const VERSION: u8 = 0x02;

#[derive(Debug, PartialEq)]
pub struct Advert {
    pub tag: Tag,
    pub sealed_battery: u8,
}

/// Parse returns the bracelet fields of a Hackstage v2 advertisement.
/// It walks the AD structures, so their order and other structures do not matter.
pub fn parse(data: &[u8]) -> Option<Advert> {
    // The decoder does not advance past a malformed structure. Stop there, or the walk never ends.
    AdStructure::decode(data)
        .map_while(Result::ok)
        .find_map(|ad| match ad {
            AdStructure::ManufacturerSpecificData { company_identifier: COMPANY_ID, payload } => {
                parse_payload(payload)
            }
            _ => None,
        })
}

fn parse_payload(payload: &[u8]) -> Option<Advert> {
    let payload: [u8; 12] = payload.try_into().ok()?;
    let [b'H', b'S', VERSION, tag @ .., sealed_battery] = payload else {
        return None;
    };
    Some(Advert { tag, sealed_battery })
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
    assert_eq!(parse(&spec_example[3..]), parse(&spec_example));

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
}
