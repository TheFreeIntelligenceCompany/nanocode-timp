use serde_json::{
    Map, Value,
    value::{RawValue, to_raw_value},
};

use crate::types::McpDelivery;

#[derive(Clone, Debug)]
pub struct WakeRouting {
    pub topic: String,
    pub fields: Map<String, Value>,
    pub payload: Box<RawValue>,
}

pub fn delivery_to_wake(delivery: &McpDelivery) -> Result<WakeRouting, serde_json::Error> {
    let payload = to_raw_value(delivery)?;
    let mut fields = Map::new();
    let topic = match delivery {
        McpDelivery::Event {
            subscription_key,
            server,
            occurrence,
            ..
        } => {
            fields.insert("server".to_owned(), Value::String(server.clone()));
            fields.insert("name".to_owned(), Value::String(occurrence.name.clone()));
            fields.insert(
                "event_id".to_owned(),
                Value::String(occurrence.event_id.clone()),
            );
            fields.insert(
                "subscription_key".to_owned(),
                Value::String(subscription_key.clone()),
            );
            format!("mcp.event:{server}:{}", occurrence.name)
        }
        McpDelivery::Gap {
            subscription_key,
            server,
            name,
            ..
        } => {
            fields.insert("server".to_owned(), Value::String(server.clone()));
            fields.insert("name".to_owned(), Value::String(name.clone()));
            fields.insert(
                "subscription_key".to_owned(),
                Value::String(subscription_key.clone()),
            );
            format!("mcp.gap:{server}:{name}")
        }
        McpDelivery::Terminated {
            subscription_key,
            server,
            name,
            ..
        } => {
            fields.insert("server".to_owned(), Value::String(server.clone()));
            fields.insert("name".to_owned(), Value::String(name.clone()));
            fields.insert(
                "subscription_key".to_owned(),
                Value::String(subscription_key.clone()),
            );
            format!("mcp.terminated:{server}:{name}")
        }
        McpDelivery::TaskUpdated {
            scope,
            call_id,
            server,
            task,
            ..
        } => {
            fields.insert("server".to_owned(), Value::String(server.clone()));
            fields.insert("scope".to_owned(), Value::String(scope.clone()));
            fields.insert("call_id".to_owned(), Value::String(call_id.clone()));
            fields.insert(
                "task_id".to_owned(),
                Value::String(task.task_id().to_owned()),
            );
            fields.insert(
                "status".to_owned(),
                Value::String(task.status().as_str().to_owned()),
            );
            format!("mcp.task:{server}:{}", task.task_id())
        }
    };
    Ok(WakeRouting {
        topic,
        fields,
        payload,
    })
}
