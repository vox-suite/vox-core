use super::{Error, RESOURCE, Result};
use crate::finance::Posting;
use chrono::{DateTime, Utc};
use reqwest::Client;
use rust_decimal::Decimal;
use serde_json::{Value, json};

struct Session<'a> {
    http: Client,
    token: &'a str,
    endpoint: &'a str,
    session: Option<String>,
}
impl Session<'_> {
    async fn rpc(&mut self, id: Option<u32>, method: &str, params: Value) -> Result<Value> {
        let mut msg = json!({"jsonrpc":"2.0","method":method,"params":params});
        if let Some(n) = id {
            msg["id"] = n.into()
        }
        let mut request = self
            .http
            .post(self.endpoint)
            .bearer_auth(self.token)
            .header("accept", "application/json, text/event-stream")
            .json(&msg);
        if method != "initialize" {
            request = request.header("MCP-Protocol-Version", "2025-06-18")
        }
        if let Some(s) = &self.session {
            request = request.header("Mcp-Session-Id", s)
        }
        let mut response = request
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|_| Error::Unavailable)?;
        if method == "initialize" {
            self.session = response
                .headers()
                .get("mcp-session-id")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
        }
        let Some(id) = id else { return Ok(Value::Null) };
        let mut bytes = Vec::new();
        let stream = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|s| s.starts_with("text/event-stream"));
        while let Some(chunk) = response.chunk().await.map_err(|_| Error::Unavailable)? {
            if bytes.len() + chunk.len() > 4_000_000 {
                return Err(Error::Unavailable);
            }
            bytes.extend_from_slice(&chunk);
            if stream
                && let Ok(text) = std::str::from_utf8(&bytes)
                && let Some(reply) = text
                    .lines()
                    .filter_map(|l| l.strip_prefix("data:"))
                    .filter_map(|s| serde_json::from_str::<Value>(s).ok())
                    .find(|v| v["id"] == id)
            {
                return result(reply, id);
            }
        }
        result(
            serde_json::from_slice(&bytes).map_err(|_| Error::Unavailable)?,
            id,
        )
    }
}
fn result(v: Value, id: u32) -> Result<Value> {
    if v["id"] != id
        || v["jsonrpc"] != "2.0"
        || !v["error"].is_null()
        || v["result"].is_null()
        || v["result"]["isError"] == true
    {
        return Err(Error::Unavailable);
    }
    Ok(v["result"].clone())
}
pub(super) async fn fetch(http: Client, token: &str) -> Result<Vec<Posting>> {
    read_transactions(http, token, RESOURCE).await
}
async fn read_transactions(http: Client, token: &str, endpoint: &str) -> Result<Vec<Posting>> {
    let mut client = Session {
        endpoint,
        http,
        token,
        session: None,
    };
    let init = client
        .rpc(
            Some(1),
            "initialize",
            json!({
                "protocolVersion":"2025-06-18",
                "clientInfo":{"name":"vox-finance","version":"1.0"},
                "capabilities":{}
            }),
        )
        .await?;
    if init["protocolVersion"] != "2025-06-18" {
        return Err(Error::Unavailable);
    }
    client
        .rpc(None, "notifications/initialized", json!({}))
        .await?;
    let tools = client.rpc(Some(2), "tools/list", json!({})).await?;
    let schema = &tools["tools"]
        .as_array()
        .and_then(|tools| tools.iter().find(|v| v["name"] == "list_transactions"))
        .ok_or(Error::Unavailable)?["inputSchema"];
    let fields = &schema["properties"];
    let mut args = json!({});
    let today = Utc::now().date_naive();
    if fields.get("start_date").is_some() && fields.get("end_date").is_some() {
        args["start_date"] = (today - chrono::Duration::days(30)).to_string().into();
        args["end_date"] = (today + chrono::Duration::days(1)).to_string().into();
    }
    let mut out = Vec::new();
    let mut expected = None;
    let mut seen = std::collections::HashSet::new();
    for page in 0..50 {
        let res = client
            .rpc(
                Some(3 + page),
                "tools/call",
                json!({"name":"list_transactions","arguments":args}),
            )
            .await?;
        let data = payload(&res)?;
        // Fold reports the match count on page one and zero on cursor pages.
        if page == 0 {
            expected = data["total_matched"].as_u64();
        }
        let rows = page_rows(&data)?;
        for row in rows {
            let entry = posting(row).ok_or_else(|| {
                tracing::warn!("Fold returned an unsupported transaction format");
                Error::Unavailable
            })?;
            if !seen.insert(entry.id.clone()) {
                return Err(Error::Unavailable);
            }
            out.push(entry);
        }
        if let Some(cursor) = data["next_cursor"].as_str().filter(|s| !s.is_empty()) {
            if fields.get("cursor").is_none() || args["cursor"] == cursor {
                return Err(Error::Unavailable);
            }
            args["cursor"] = cursor.into();
        } else if data["has_more"] == true
            || data["total"].as_u64().is_some_and(|t| t > out.len() as u64)
        {
            if fields.get("page").is_none() || rows.is_empty() {
                return Err(Error::Unavailable);
            }
            args["page"] = (page + 2).into();
        } else {
            if expected.is_some_and(|n| n != out.len() as u64) {
                tracing::warn!("Incomplete Fold transaction page sequence");
                return Err(Error::Unavailable);
            }
            return Ok(out);
        }
    }
    Err(Error::Unavailable)
}
fn page_rows(data: &Value) -> Result<&[Value]> {
    let rows = match data.get("transactions") {
        Some(Value::Null) if data["count"] == 0 => &[][..],
        value => value
            .unwrap_or(data)
            .as_array()
            .ok_or(Error::Unavailable)?
            .as_slice(),
    };
    if data["count"]
        .as_u64()
        .is_some_and(|n| n != rows.len() as u64)
    {
        return Err(Error::Unavailable);
    }
    Ok(rows)
}

fn payload(v: &Value) -> Result<Value> {
    if !v["structuredContent"].is_null() {
        return Ok(v["structuredContent"].clone());
    }
    let content = v["content"]
        .as_array()
        .filter(|a| a.len() == 1)
        .ok_or(Error::Unavailable)?;
    serde_json::from_str(content[0]["text"].as_str().ok_or(Error::Unavailable)?)
        .map_err(|_| Error::Unavailable)
}
fn posting(v: &Value) -> Option<Posting> {
    let id = v
        .get("transaction_id")
        .or_else(|| v.get("id"))?
        .as_str()?
        .trim();
    if id.is_empty() || id.len() > 200 || id.chars().any(char::is_control) || v["currency"] != "INR"
    {
        return None;
    }
    let occurred_at = v
        .get("date")
        .or_else(|| v.get("occurred_at"))
        .or_else(|| v.get("transaction_date"))
        .or_else(|| v.get("timestamp"))?
        .as_str()?
        .parse::<DateTime<Utc>>()
        .ok()?;
    let direction = match v
        .get("direction")
        .or_else(|| v.get("type"))?
        .as_str()?
        .to_ascii_lowercase()
        .as_str()
    {
        "debit" => "debit",
        "credit" => "credit",
        _ => return None,
    };
    let amount = &v["amount"];
    let value = amount
        .as_str()
        .map(str::to_owned)
        .or_else(|| amount.as_number().map(ToString::to_string))?;
    let minor = value
        .parse::<Decimal>()
        .ok()?
        .checked_mul(Decimal::from(100))?;
    if minor <= Decimal::ZERO || !minor.fract().is_zero() {
        return None;
    }
    let merchant = v["merchant_name"]
        .as_str()
        .or_else(|| v["merchant"].as_str())
        .or_else(|| v["merchant"]["name"].as_str())
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control())
        .take(160)
        .collect();
    Some(Posting {
        id: id.into(),
        amount_minor: minor.try_into().ok()?,
        direction,
        occurred_at,
        merchant,
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn read_only_session_paginates_and_preserves_two_distinct_purchases() {
        use axum::{Json, Router, http::HeaderMap, routing::post};
        let router=Router::new().route("/",post(|headers:HeaderMap,Json(v):Json<Value>|async move{
            assert_eq!(headers["authorization"],"Bearer test-only");
            if v["method"]!="initialize"{assert_eq!(headers["mcp-session-id"],"session")}
            let result=match v["method"].as_str().unwrap(){
                "initialize"=>json!({"protocolVersion":"2025-06-18"}),
                "notifications/initialized"=>json!({}),
                "tools/list"=>json!({"tools":[{"name":"list_transactions","inputSchema":{"properties":{"cursor":{}}}}]}),
                "tools/call"=>{
                    assert_eq!(v["params"]["name"],"list_transactions");
                    let second=v["params"]["arguments"]["cursor"]=="next";
                    json!({"structuredContent":{
                        "transactions":[{"id":if second{"two"}else{"one"},"amount":99.99,"currency":"INR","type":"DEBIT","date":"2026-12-15T09:00:00Z","merchant_name":"Coffee shop"}],
                        "count":1,"total_matched":if second{0}else{2},"next_cursor":if second{None}else{Some("next")}
                    }})
                }
                _=>panic!("unexpected RPC")
            };
            ([("mcp-session-id","session")],Json(json!({"id":v["id"],"jsonrpc":"2.0","result":result})))
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let rows = read_transactions(Client::new(), "test-only", &endpoint)
            .await
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert_ne!(rows[0].id, rows[1].id);
        assert_eq!(rows[0].amount_minor, 9999);
        assert_eq!(rows[0].merchant, "Coffee shop");
        task.abort();
    }
    #[test]
    fn fold_credit_with_nullable_merchant() {
        let row = json!({"id":"txn2","type":"CREDIT","currency":"INR","amount":12,
            "date":"2026-12-15T10:30:00Z","merchant_name":null,"narration":"private"});
        let p = posting(&row).expect("Fold date is an RFC3339 timestamp");
        assert_eq!(p.direction, "credit");
        assert_eq!(p.amount_minor, 1200);
        assert_eq!(p.merchant, "");
        assert_eq!(p.occurred_at.to_rfc3339(), "2026-12-15T10:30:00+00:00");
    }
    #[test]
    fn empty_and_truncated_pages_are_distinct() {
        assert!(
            page_rows(&json!({"transactions":null,"count":0}))
                .unwrap()
                .is_empty()
        );
        assert!(page_rows(&json!({"transactions":null,"count":1})).is_err());
        assert!(page_rows(&json!({"transactions":[],"count":1})).is_err());
        assert!(page_rows(&json!({"count":0})).is_err());
    }
    #[test]
    fn exact_inr_and_timestamp() {
        let mut row = json!({"id":"txn1","amount":"123.45","type":"DEBIT","currency":"INR","timestamp":"2026-12-16T05:30:00+05:30"});
        let p = posting(&row).unwrap();
        assert_eq!(p.amount_minor, 12345);
        assert_eq!(p.occurred_at.to_rfc3339(), "2026-12-16T00:00:00+00:00");
        for (k, x) in [
            ("amount", json!("3.001")),
            ("amount", json!(-1)),
            ("id", json!("")),
            ("type", json!("unknown")),
            ("currency", json!("USD")),
        ] {
            let old = row[k].take();
            row[k] = x;
            assert!(posting(&row).is_none());
            row[k] = old;
        }
    }
    #[test]
    fn no_free_text_or_tool_errors() {
        assert!(payload(&json!({"content":[{"text":"INR 100 paid"}]})).is_err());
        assert!(result(json!({"id":1,"jsonrpc":"2.0","result":{"isError":true}}), 1).is_err());
        assert_eq!(
            payload(&json!({"content":[{"text":"[]"}]})).unwrap(),
            json!([])
        );
    }
}
