//! Read-only module inspection. TYPE chooses a fixed command, so restricted
//! users need no MODULE LIST or COMMAND access. An unrecognized type never
//! becomes a command name or triggers a probe.
use crate::redis::value::{serialize, SerializedValue};
use redis::{aio::ConnectionLike, ErrorKind, Value};

const INVALID: &str = "Unexpected Redis module inspection reply";
const MAX_FIELDS: usize = 32;
const MAX_SCALAR_BYTES: usize = 128;

#[derive(Debug)]
pub(crate) enum Preview {
    Unknown,
    Unavailable(&'static str),
    Rows {
        rows: Vec<(SerializedValue, SerializedValue)>,
        truncated: bool,
    },
}

pub(crate) async fn inspect(
    connection: &mut (impl ConnectionLike + Send),
    kind: &str,
    key: &[u8],
    limit: u32,
) -> Result<Preview, String> {
    let name = match kind {
        "TSDB-TYPE" => "TS.REVRANGE",
        "MBbloom--" => "BF.INFO",
        "MBbloomCF" => "CF.INFO",
        "CMSk-TYPE" => "CMS.INFO",
        "TopK-TYPE" => "TOPK.INFO",
        "TDIS-TYPE" => "TDIGEST.INFO",
        _ => return Ok(Preview::Unknown),
    };
    let mut command = redis::cmd(name);
    command.arg(key);
    let series = name == "TS.REVRANGE";
    if series {
        // TS.INFO can contain arbitrary labels and compaction rules. Read
        // only recent samples and one lookahead to detect a longer series.
        if !(1..=10_000).contains(&limit) {
            return Err("Invalid Redis sample limit".into());
        }
        command.arg("-").arg("+").arg("COUNT").arg(limit + 1);
    }
    match command.query_async::<Value>(connection).await {
        Ok(reply) if series => samples(reply, limit as usize),
        Ok(reply) => statistics(reply),
        Err(error) => match error.kind() {
            // Keep TYPE, TTL and encoding visible after an ACL denial,
            // key race or missing module. Do not echo server text or retry.
            ErrorKind::ResponseError | ErrorKind::ExtensionError => Ok(Preview::Unavailable(name)),
            _ => Err(format!("Could not complete Redis {name} inspection")),
        },
    }
}

fn short_text(value: &Value) -> bool {
    match value {
        Value::SimpleString(s) => s.len() <= MAX_SCALAR_BYTES,
        Value::BulkString(bytes) => bytes.len() <= MAX_SCALAR_BYTES,
        _ => false,
    }
}

fn number(value: &Value) -> bool {
    matches!(value, Value::Int(_) | Value::Double(_)) || short_text(value)
}

fn statistics(reply: Value) -> Result<Preview, String> {
    // RESP2 uses a flat alternating array. RESP3 can use a map. Keep the
    // module's own field names and units, including nil expansion rates.
    let mut rows = Vec::new();
    for (name, value) in reply.into_map_iter().map_err(|_| INVALID)? {
        if rows.len() == MAX_FIELDS
            || !short_text(&name)
            || !(matches!(value, Value::Nil) || number(&value))
        {
            return Err(INVALID.into());
        }
        rows.push((serialize(name), serialize(value)));
    }
    if rows.is_empty() {
        return Err(INVALID.into());
    }
    Ok(Preview::Rows {
        rows,
        truncated: false,
    })
}

fn samples(reply: Value, limit: usize) -> Result<Preview, String> {
    let Value::Array(samples) = reply else {
        return Err(INVALID.into());
    };
    if samples.len() > limit + 1 {
        return Err(INVALID.into());
    }
    let truncated = samples.len() > limit;
    let mut rows = Vec::with_capacity(samples.len().min(limit));
    for sample in samples.into_iter().take(limit) {
        let Value::Array(pair) = sample else {
            return Err(INVALID.into());
        };
        let [timestamp, value]: [Value; 2] = pair.try_into().map_err(|_| INVALID)?;
        if !matches!(timestamp, Value::Int(0..)) || !number(&value) {
            return Err(INVALID.into());
        }
        rows.push((serialize(timestamp), serialize(value)));
    }
    Ok(Preview::Rows { rows, truncated })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Once {
        expected: Vec<&'static str>,
        reply: Option<redis::RedisResult<Value>>,
    }

    impl ConnectionLike for Once {
        fn req_packed_command<'a>(
            &'a mut self,
            cmd: &'a redis::Cmd,
        ) -> redis::RedisFuture<'a, Value> {
            let args = cmd.args_iter().map(|arg| match arg {
                redis::Arg::Simple(s) => std::str::from_utf8(s).unwrap(),
                redis::Arg::Cursor => panic!("unexpected cursor"),
            });
            assert!(args.eq(self.expected.iter().copied()));
            let reply = self.reply.take().expect("unexpected extra command");
            Box::pin(async move { reply })
        }

        fn req_packed_commands<'a>(
            &'a mut self,
            _: &'a redis::Pipeline,
            _: usize,
            _: usize,
        ) -> redis::RedisFuture<'a, Vec<Value>> {
            panic!("unexpected pipeline")
        }

        fn get_db(&self) -> i64 {
            0
        }
    }

    #[tokio::test]
    async fn timeseries_looks_ahead_once_and_keeps_resp2_and_resp3_samples_in_order() {
        let mut conn = Once {
            expected: vec!["TS.REVRANGE", "cpu a", "-", "+", "COUNT", "3"],
            reply: Some(Ok(Value::Array(vec![
                Value::Array(vec![Value::Int(30), Value::Double(2.5)]),
                Value::Array(vec![Value::Int(20), Value::BulkString(b"1.25".to_vec())]),
                Value::Array(vec![Value::Int(10), Value::Int(1)]),
            ]))),
        };
        let Preview::Rows { rows, truncated } =
            inspect(&mut conn, "TSDB-TYPE", b"cpu a", 2).await.unwrap()
        else {
            panic!("missing samples");
        };
        assert!(truncated);
        assert_eq!(
            rows,
            [
                (
                    SerializedValue::Int { value: 30 },
                    crate::redis::value::encode_string(b"2.5".to_vec())
                ),
                (
                    SerializedValue::Int { value: 20 },
                    crate::redis::value::encode_string(b"1.25".to_vec())
                ),
            ]
        );
    }

    #[tokio::test]
    async fn unknown_types_skip_io_and_denials_preserve_the_key_inspector() {
        let mut conn = Once {
            expected: vec!["BF.INFO", "visitors"],
            reply: Some(Err(
                (ErrorKind::ExtensionError, "NOPERM private details").into()
            )),
        };
        assert!(matches!(
            inspect(&mut conn, "Unknown", b"visitors", 200)
                .await
                .unwrap(),
            Preview::Unknown
        ));
        assert!(matches!(
            inspect(&mut conn, "MBbloom--", b"visitors", 200)
                .await
                .unwrap(),
            Preview::Unavailable("BF.INFO")
        ));
        assert!(conn.reply.is_none());
    }

    #[test]
    fn statistics_accept_resp_maps_and_pairs_but_reject_unbounded_shapes() {
        let label = Value::SimpleString("Expansion rate".into());
        let resp2 = Value::Array(vec![label.clone(), Value::Nil]);
        let resp3 = Value::Map(vec![(label.clone(), Value::Nil)]);
        for reply in [resp2, resp3] {
            let Preview::Rows { rows, truncated } = statistics(reply).unwrap() else {
                panic!("missing statistics");
            };
            assert!(!truncated);
            assert_eq!(rows, [(serialize(label.clone()), SerializedValue::Nil)]);
        }
        assert!(statistics(Value::Map(vec![(label.clone(), Value::Array(vec![]))])).is_err());
        assert!(statistics(Value::Array(vec![label.clone()])).is_err());
        assert!(statistics(Value::Map(vec![(label, Value::Int(0)); MAX_FIELDS + 1])).is_err());
        assert!(samples(Value::Array(vec![Value::Nil; 4]), 2).is_err());
    }
}
