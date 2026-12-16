use std::collections::HashMap;
use std::sync::{Arc, Mutex};

struct Held(Mutex<HashMap<u64, Vec<u8>>>);

impl nanocode_sync::ExternalStore for Held {
    fn put(&self, id: u64, bytes: &[u8]) -> bool {
        self.0
            .lock()
            .expect("the external store lock")
            .insert(id, bytes.to_vec());
        true
    }

    fn get(&self, id: u64) -> Option<Vec<u8>> {
        self.0
            .lock()
            .expect("the external store lock")
            .get(&id)
            .cloned()
    }

    fn drop_blob(&self, id: u64) {
        self.0.lock().expect("the external store lock").remove(&id);
    }
}

pub fn install() {
    nanocode_sync::install_external_store(Arc::new(Held(Mutex::new(HashMap::new()))));
}
