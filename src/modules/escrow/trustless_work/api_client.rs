use reqwest::Method;
use rust_decimal::{prelude::ToPrimitive, Decimal};
use serde_json::{Number, Value};
use stellar_base::network::Network;
use stellar_xdr::{Limits, ReadXdr, TransactionEnvelope, TransactionResult};
use tracing::debug;

use crate::{error::AppError, state::AppState};

pub(crate) fn decimal_json_number(value: Decimal, field_name: &str) -> Result<Value, AppError> {
    let number = value
        .to_f64()
        .and_then(Number::from_f64)
        .ok_or_else(|| AppError::internal(format!("Invalid {field_name}")))?;
    let encoded = number.to_string();
    let round_trip = encoded
        .parse::<Decimal>()
        .or_else(|_| Decimal::from_scientific(&encoded))
        .map_err(|_| AppError::bad_request(format!("Invalid {field_name}")))?;
    if round_trip != value {
        return Err(AppError::bad_request(format!(
            "{field_name} cannot be represented accurately"
        )));
    }

    Ok(Value::Number(number))
}

pub(crate) fn decimal_json_string(value: Decimal, field_name: &str) -> Result<Value, AppError> {
    if value <= Decimal::ZERO {
        return Err(AppError::bad_request(format!(
            "{field_name} must be greater than zero"
        )));
    }
    Ok(Value::String(value.normalize().to_string()))
}

pub async fn tw_fetch(
    state: &AppState,
    path: &str,
    method: Method,
    body: Option<Value>,
) -> Result<Value, AppError> {
    let api_key = state.config.trustless_work_api_key.as_str();
    let base_url = state.config.trustless_work_base_url.as_str();

    let url = format!("{}{}", base_url, path);

    debug!(%url, ?method, "TrustlessWork request");

    let mut request = state
        .http_client
        .request(method.clone(), &url)
        .header("Content-Type", "application/json")
        .header("x-api-key", api_key);

    if let Some(body) = &body {
        request = request.json(body);
    }

    let response = request.send().await.map_err(|error| {
        AppError::internal(format!("[Trustless-Work] : request failed: {error}"))
    })?;

    let status = response.status();
    let text = response.text().await.map_err(|error| {
        AppError::internal(format!("[Trustless-Work] : response read failed: {error}"))
    })?;

    if !status.is_success() {
        let mut message = format!("[Trustless-Work] : {method} {path} → {status}: {text}");
        if path == "/helper/send-transaction" {
            if let Some(xdr) = body.as_ref().and_then(|body| body["signedXdr"].as_str()) {
                let diagnostic = submission_diagnostic(state, xdr).await;
                message.push_str(&format!("; {diagnostic}"));
            }
        }
        if status.is_client_error() {
            return Err(AppError::bad_request(message));
        }
        return Err(AppError::internal(message));
    }

    if text.trim().is_empty() {
        return Ok(Value::Null);
    }

    serde_json::from_str(&text).map_err(|error| {
        AppError::internal(format!("[Trustless-Work] : JSON parse failed: {error}"))
    })
}

fn diagnostic_limits() -> Limits {
    Limits {
        depth: 128,
        len: 1024 * 1024,
    }
}

fn transaction_hash(xdr: &str, mainnet: bool) -> Result<String, String> {
    if xdr.len() > 2 * 1024 * 1024 {
        return Err("transaction XDR exceeds diagnostic limit".into());
    }
    let network = if mainnet {
        Network::new_public()
    } else {
        Network::new_test()
    };
    let network_id = network
        .network_id()
        .try_into()
        .map_err(|_| "invalid network ID".to_string())?;
    let envelope = TransactionEnvelope::from_xdr_base64(xdr.trim(), diagnostic_limits())
        .map_err(|error| format!("cannot decode transaction: {error}"))?;
    envelope
        .hash(network_id)
        .map(hex::encode)
        .map_err(|error| error.to_string())
}

fn transaction_result(body: &Value) -> Result<String, String> {
    let xdr = body["result_xdr"]
        .as_str()
        .ok_or("Horizon response missing result_xdr")?;
    if xdr.len() > 2 * 1024 * 1024 {
        return Err("result XDR exceeds diagnostic limit".into());
    }
    let result = TransactionResult::from_xdr_base64(xdr, diagnostic_limits())
        .map_err(|error| format!("cannot decode transaction result: {error}"))?;
    Ok(format!("Stellar result={:?}", result.result))
}

async fn submission_diagnostic(state: &AppState, xdr: &str) -> String {
    let mainnet = state.config.is_mainnet();
    let network = if mainnet { "mainnet" } else { "testnet" };
    let hash = match transaction_hash(xdr, mainnet) {
        Ok(hash) => hash,
        Err(error) => return format!("network={network}; diagnostic unavailable: {error}"),
    };
    let horizon = if mainnet {
        "https://horizon.stellar.org"
    } else {
        "https://horizon-testnet.stellar.org"
    };
    // Failed transactions may not be indexed yet; retain the hash and original error either way.
    let lookup = async {
        let response = state
            .http_client
            .get(format!("{horizon}/transactions/{hash}"))
            .send()
            .await
            .map_err(|error| error.to_string())?;
        if !response.status().is_success() {
            return Err(format!("Horizon returned {}", response.status()));
        }
        let body = response
            .json::<Value>()
            .await
            .map_err(|error| error.to_string())?;
        transaction_result(&body)
    };
    let detail = match tokio::time::timeout(std::time::Duration::from_secs(5), lookup).await {
        Ok(Ok(detail)) => detail,
        Ok(Err(error)) => format!("diagnostic unavailable: {error}"),
        Err(_) => "diagnostic unavailable: Horizon lookup timed out".into(),
    };
    format!("network={network}; transaction_hash={hash}; {detail}")
}

pub async fn health_check(state: &AppState) -> Result<Value, AppError> {
    let escrow_address = state.config.trustless_work_health_escrow_contract.as_str();
    let path = format!(
        "/helper/get-multiple-escrow-balance?addresses[]={}",
        escrow_address
    );

    let response = tw_fetch(state, &path, Method::GET, None).await?;

    if response.is_array() {
        Ok(response)
    } else {
        Err(AppError::internal(format!(
            "TrustlessWork health check failed: {}",
            response
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal::Decimal;
    use stellar_xdr::{OperationResult, TransactionResultExt, TransactionResultResult, WriteXdr};

    #[test]
    fn diagnostic_hash_depends_on_network_but_not_signatures() {
        let xdr = "AAAAAgAAAACITTAVWHY+p9yczx3PmcK4HKSYQ8nysNxoLnxusInt3gAAAGQAAAAAAAAAewAAAAEAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAEAAAAAAAAABQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        let hash = transaction_hash(xdr, false).unwrap();
        assert_eq!(hash.len(), 64);
        assert_ne!(hash, transaction_hash(xdr, true).unwrap());
        let mut envelope = TransactionEnvelope::from_xdr_base64(xdr, diagnostic_limits()).unwrap();
        if let TransactionEnvelope::Tx(tx) = &mut envelope {
            tx.signatures = vec![stellar_xdr::DecoratedSignature {
                hint: stellar_xdr::SignatureHint([0; 4]),
                signature: vec![0; 64].try_into().unwrap(),
            }]
            .try_into()
            .unwrap();
        }
        assert_eq!(
            hash,
            transaction_hash(&envelope.to_xdr_base64(diagnostic_limits()).unwrap(), false).unwrap()
        );
        assert!(transaction_hash("invalid", false).is_err());
        assert!(transaction_hash(&"A".repeat(2 * 1024 * 1024 + 1), false).is_err());
    }

    #[test]
    fn diagnostic_decodes_the_operation_failure() {
        let result = TransactionResult {
            fee_charged: 100,
            result: TransactionResultResult::TxFailed(
                vec![OperationResult::OpBadAuth].try_into().unwrap(),
            ),
            ext: TransactionResultExt::V0,
        };
        let body = serde_json::json!({
            "result_xdr": result.to_xdr_base64(diagnostic_limits()).unwrap()
        });
        let detail = transaction_result(&body).unwrap();
        assert!(detail.contains("TxFailed"));
        assert!(detail.contains("OpBadAuth"));
        assert!(transaction_result(&serde_json::json!({})).is_err());
        assert!(transaction_result(&serde_json::json!({"result_xdr": "invalid"})).is_err());
    }

    #[test]
    fn decimal_json_string_formats_fund_amount() {
        let value = decimal_json_string(Decimal::new(1, 2), "amount").unwrap();
        assert_eq!(value, Value::String("0.01".into()));
    }

    #[test]
    fn decimal_json_number_rejects_precision_loss() {
        assert!(decimal_json_number(Decimal::new(1, 7), "amount").is_ok());
        assert!(decimal_json_number(Decimal::new(12345678, 7), "amount").is_ok());
        assert!(decimal_json_number(Decimal::from(9_007_199_254_740_993_u64), "amount").is_err());
    }
}
