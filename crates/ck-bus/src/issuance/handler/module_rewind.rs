use cortexkit_bus_naming::{AccountNames, EVENT_CONSUMERS};
use serde_json::{json, Value};
use subc_protocol::Principal;

use crate::{
    bootstrap::module_durables,
    grants::{DELIVERY_AUTHORITY_MODULE, FLOW_ENGINE_MODULE},
    issuance::{code, log_event, Issuance, Refusal},
    membership,
};

use super::principal_label;

pub(super) const OP: &str = "ckbus.module_reader_rewind";
pub(super) const CAPABILITY: &str = "module-reader-rewind/v1";
const FAILED: &str = "ckbus_module_reader_rewind_failed";

pub(super) async fn answer(
    principal: Option<&Principal>,
    unscoped_classic: bool,
    params: &Value,
    issuance: &Issuance,
) -> Result<Value, Refusal> {
    let result = match principal {
        Some(Principal::Reserved { module_id }) if unscoped_classic => {
            rewind(module_id, params, issuance).await
        }
        _ => Err(Refusal::new(
            membership::code::CALLER_NOT_PERMITTED,
            format!("{OP} requires an unscoped route from a daemon-attested module"),
        )),
    };
    log_event(
        OP,
        json!({
            "principal": principal_label(principal),
            "outcome": match &result {
                Ok(answer) => answer["outcome"].as_str().expect("rewind has an outcome"),
                Err(refusal) => refusal.code,
            },
        }),
    );
    result
}

async fn rewind(module_id: &str, params: &Value, issuance: &Issuance) -> Result<Value, Refusal> {
    let stream = match params["stream"].as_str() {
        Some(stream @ ("EVENT" | "PEER" | "WAKE")) => stream,
        _ => return Err(bad_request("params.stream must be EVENT, PEER or WAKE")),
    };
    let after_seq = params["after_seq"]
        .as_u64()
        .ok_or_else(|| bad_request("params.after_seq must be an unsigned integer"))?;
    let requested = params
        .get("durable")
        .map(|value| {
            value
                .as_str()
                .filter(|name| !name.is_empty())
                .ok_or_else(|| bad_request("params.durable must be a nonempty string"))
        })
        .transpose()?;
    let plane = issuance.plane_source().current().ok_or_else(|| {
        Refusal::new(
            code::NOT_READY,
            "bootstrap has not finished; no box account connection yet",
        )
    })?;
    let streams = plane.names.streams();
    let stream_name = match stream {
        "EVENT" => &streams.event,
        "PEER" => &streams.peer,
        _ => &streams.wake,
    };
    let base = AccountNames::module_consumer_name(module_id).ok();
    let readers = module_durables::planned(&plane.names)
        .map_err(|error| Refusal::new(FAILED, error))?
        .into_iter()
        .filter(|reader| {
            reader.stream == *stream_name
                && match stream {
                    "EVENT" => {
                        EVENT_CONSUMERS.iter().any(|entry| {
                            entry.module_id == module_id && entry.durable == reader.durable
                        }) || (module_id == FLOW_ENGINE_MODULE
                            && base.as_ref() == Some(&reader.durable))
                    }
                    _ => {
                        module_id == DELIVERY_AUTHORITY_MODULE
                            && base.as_ref() == Some(&reader.durable)
                    }
                }
        })
        .collect::<Vec<_>>();

    let reader = match requested {
        Some(durable) => readers.iter().find(|reader| reader.durable == durable),
        None => match readers.as_slice() {
            [reader] => Some(reader),
            [] => None,
            many => {
                let choices = many
                    .iter()
                    .map(|reader| reader.durable.as_str())
                    .collect::<Vec<_>>();
                return Err(bad_request(format!(
                    "params.durable is required on {stream}: {}",
                    choices.join(", ")
                )));
            }
        },
    }
    .ok_or_else(|| {
        Refusal::new(
            membership::code::CALLER_NOT_PERMITTED,
            format!("reserved:{module_id} does not own the requested local reader on {stream}"),
        )
    })?;

    let result = issuance
        .rewinds
        .rewind(&*plane.box_plane, reader, after_seq)
        .await
        .map_err(|error| Refusal::new(FAILED, error.message))?;
    let mut answer = json!({
        "outcome": result.outcome,
        "stream": stream,
        "durable": reader.durable,
        "previous_ack_floor": result.previous_ack_floor,
    });
    if let Some(from_seq) = result.from_seq {
        answer["from_seq"] = json!(from_seq);
    }
    if result.lost {
        answer["lost"] = json!(true);
    }
    Ok(answer)
}

fn bad_request(message: impl Into<String>) -> Refusal {
    Refusal::new(code::BAD_REQUEST, message)
}
