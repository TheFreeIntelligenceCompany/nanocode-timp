pub struct RecordFormat {
    pub family: &'static str,
    pub version: u8,
    pub release: Option<&'static str>,
    pub written: bool,
}

pub const RECORD_FORMATS: [RecordFormat; 2] = [
    RecordFormat {
        family: "gate_wakes",
        version: 1,
        release: None,
        written: false,
    },
    RecordFormat {
        family: "gate_holds",
        version: 1,
        release: None,
        written: false,
    },
];
