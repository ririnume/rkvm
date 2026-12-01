use serde::Deserialize;
use std::ffi::{CStr, CString};

#[derive(Deserialize, Clone)]
#[serde(rename_all = "kebab-case")]
pub struct DeviceSpec {
    name: Option<CString>,
    vendor_id: Option<u16>,
    product_id: Option<u16>,
}

impl DeviceSpec {
    pub fn matches(&self, name: &CStr, vendor_id: u16, product_id: u16) -> bool {
        self.name.as_deref().map_or(true, |value| value == name)
            && self.vendor_id.map_or(true, |value| value == vendor_id)
            && self.product_id.map_or(true, |value| value == product_id)
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn matches_only_configured_fields() {
        let spec = DeviceSpec {
            name: Some(CString::new("keyboard").unwrap()),
            vendor_id: Some(1),
            product_id: None,
        };

        assert!(spec.matches(c"keyboard", 1, 2));
        assert!(!spec.matches(c"mouse", 1, 2));
        assert!(!spec.matches(c"keyboard", 2, 2));
    }
}
