use std::str::FromStr;
use std::sync::LazyLock;

use regex::Regex;
use reqwest::Method;
use rust_decimal::Decimal;
use serde_json::{json, Value};

use tracing::info;

use crate::{
    error::AppError,
    infra::{queue::BountyJobData, stellar::signer::sign_and_send_transaction},
    modules::{
        bounty::repository::upsert_assignment,
        contributor::repository::ensure_contributor,
        escrow::{
            milestone::MilestoneStatus,
            trustless_work::{
                api_client::tw_fetch,
                escrow_service::{
                    restore_released_milestone_evidence, strip_escrow_metadata, TrustlessWorkAPI,
                },
            },
        },
    },
    shared::models::{Bounty, Repo},
    state::AppState,
};

static ISSUE_NUMBER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:close|closes|closed|fix|fixes|fixed|resolve|resolves|resolved)[:\s]*#\s*(\d+)",
    )
    .expect("valid issue number regex")
});

static MANUAL_AMOUNT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)@trustless-oss\s+([0-9]+(?:\.[0-9]+)?)\b").expect("valid manual amount regex")
});

static WORK_COMPLETION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)@trustless-oss\s+/?(?:pay|split|work|work-completion|completion)\s+([0-9]+(?:\.[0-9]+)?)(\s*%)?")
        .expect("valid work completion regex")
});

static REJECTED_CMD_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)@trustless-oss\s+/?(?:reject|rejected|no|invalid)\b")
        .expect("valid reject regex")
});

static WALLET_CMD_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)@trustless-oss\s+/?(?:wallet|address|connect|change-address|ch-wallet|ch-address|ch-add)\b",
    )
        .expect("valid wallet regex")
});

static HELP_CMD_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)@trustless-oss\s+/?(?:help|--h|h)\b").expect("valid help regex")
});

static RETRY_CMD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)@trustless-oss\s+/?retry\b").expect("valid retry regex"));

pub fn extract_issue_number(body: Option<&str>) -> Option<i32> {
    let body = body?;
    ISSUE_NUMBER_RE
        .captures(body)
        .and_then(|caps| caps.get(1))
        .and_then(|m| m.as_str().parse().ok())
}

pub fn extract_issue_numbers(body: Option<&str>) -> Vec<i32> {
    let mut numbers = Vec::new();
    for captures in ISSUE_NUMBER_RE.captures_iter(body.unwrap_or_default()) {
        if let Ok(number) = captures[1].parse::<i32>() {
            if number > 0 && !numbers.contains(&number) {
                numbers.push(number);
            }
        }
    }
    numbers
}

pub fn extract_manual_amount(body: Option<&str>) -> Option<Decimal> {
    let body = body?;
    let amount_str = MANUAL_AMOUNT_RE.captures(body)?.get(1)?.as_str();
    let amount: Decimal = amount_str.parse().ok()?;
    if amount <= Decimal::ZERO {
        return None;
    }
    Some(amount)
}

pub fn has_rejected_label(labels: &[Value]) -> bool {
    labels.iter().any(|label| {
        label
            .get("name")
            .and_then(|name| name.as_str())
            .is_some_and(|name| name.eq_ignore_ascii_case("rejected"))
    })
}

pub fn is_privileged_association(association: &str) -> bool {
    matches!(
        association.trim().to_ascii_uppercase().as_str(),
        "OWNER" | "MEMBER" | "COLLABORATOR"
    )
}

pub fn payout_request(body: &str) -> Option<crate::modules::bounty::payout::PayoutRequest> {
    let captures = WORK_COMPLETION_RE.captures(body)?;
    let amount = Decimal::from_str(captures.get(1)?.as_str()).ok()?;
    Some(if captures.get(2).is_some() {
        crate::modules::bounty::payout::PayoutRequest::Percentage(amount)
    } else {
        crate::modules::bounty::payout::PayoutRequest::Fixed(amount)
    })
}

pub fn is_reject_command(body: &str) -> bool {
    REJECTED_CMD_RE.is_match(body)
}

pub fn is_wallet_command(body: &str) -> bool {
    WALLET_CMD_RE.is_match(body)
}

pub fn is_help_command(body: &str) -> bool {
    HELP_CMD_RE.is_match(body)
}

pub fn is_retry_command(body: &str) -> bool {
    RETRY_CMD_RE.is_match(body)
}

/// Adopt a GitHub assignee that was set *before* the bounty record existed.
///
/// The `issues.assigned` webhook returns early when no bounty row exists yet, so
/// assigning first and pricing later (via label or `@trustless-oss <amount>`)
/// would leave the fresh bounty stuck `open` with no assignee and no automation.
/// This records that pre-existing assignment and resumes the bounty flow, mirroring
/// `handle_issue_assigned`.
pub async fn adopt_existing_assignee(
    state: &AppState,
    issue: &Value,
    bounty: &Bounty,
) -> Result<(), AppError> {
    let assignee = issue
        .get("assignees")
        .and_then(Value::as_array)
        .and_then(|list| list.first());

    let Some(assignee) = assignee.filter(|a| !a.is_null()) else {
        return Ok(());
    };

    let assignee_github_id = assignee.get("id").and_then(Value::as_i64).unwrap_or(0);
    let assignee_login = assignee
        .get("login")
        .and_then(Value::as_str)
        .unwrap_or("contributor");
    if assignee_github_id == 0 {
        return Ok(());
    }

    let profile = ensure_contributor(state, assignee_github_id, assignee_login).await?;
    if bounty.assignee_id.is_none() {
        upsert_assignment(state, bounty.id, profile.id).await?;
    }

    let outcome = state
        .queue
        .enqueue_advance_issue(BountyJobData::new(bounty.id, "reward-configured").notifying())
        .await?;

    info!(
        issue = bounty.github_issue_number,
        assignee = assignee_login,
        outcome = outcome.label(),
        "adopted pre-existing GitHub assignee after reward was configured"
    );
    Ok(())
}

pub fn labels_from_payload(issue: &Value) -> Vec<Value> {
    issue
        .get("labels")
        .and_then(|labels| labels.as_array())
        .cloned()
        .unwrap_or_default()
}

pub fn explorer_tx_url(state: &AppState, tx_hash: &str, contract_id: &str) -> String {
    let network = if state.config.is_mainnet() {
        "public"
    } else {
        "testnet"
    };
    if tx_hash != "success" {
        format!("https://stellar.expert/explorer/{network}/tx/{tx_hash}")
    } else {
        format!("https://stellar.expert/explorer/{network}/contract/{contract_id}")
    }
}

pub async fn sync_repo_balance(state: &AppState, repo: &mut Repo) -> Result<(), AppError> {
    if repo
        .escrow_contract_id
        .as_deref()
        .is_none_or(|id| id.trim().is_empty())
    {
        return Ok(());
    }

    let balance = crate::modules::escrow::trustless_work::escrow_service::TrustlessWorkAPI::new(
        state.clone(),
    )
    .sync_balance(repo)
    .await?;
    repo.escrow_balance = Some(balance);
    Ok(())
}

pub async fn dispute_milestone(
    state: &AppState,
    contract_id: &str,
    milestone_index: i32,
    platform_key: &str,
) -> Result<(), AppError> {
    let result = tw_fetch(
        state,
        "/escrow/multi-release/dispute-milestone",
        Method::POST,
        Some(json!({
            "signer": platform_key,
            "contractId": contract_id,
            "milestoneIndex": milestone_index.to_string(),
        })),
    )
    .await;

    match result {
        Ok(response) => {
            let unsigned = response
                .get("unsignedTransaction")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    AppError::internal("dispute-milestone response is missing unsignedTransaction")
                })?;
            sign_and_send_transaction(state, unsigned, None).await?;
            Ok(())
        }
        Err(error) if error.to_string().contains("already in dispute") => Ok(()),
        Err(error) => Err(error),
    }
}

pub async fn resolve_milestone_dispute(
    state: &AppState,
    repo: &Repo,
    milestone_index: i32,
    total_amount: rust_decimal::Decimal,
    distributions: Vec<crate::modules::bounty::payout::PayoutDistribution>,
) -> Result<(), AppError> {
    crate::modules::bounty::payout::PayoutDistribution::validate_total(
        total_amount,
        &distributions,
    )?;

    // `rust_decimal` is configured with `serde-with-str`, but Trustless Work
    // validates distribution amounts as JSON numbers.
    let distributions = distributions
        .into_iter()
        .map(|distribution| {
            Ok(json!({
                "address": distribution.address,
                "amount": crate::modules::escrow::trustless_work::api_client::decimal_json_number(
                    distribution.amount,
                    "distribution amount",
                )?,
            }))
        })
        .collect::<Result<Vec<_>, AppError>>()?;

    let platform_key = state.config.platform_stellar_public_key.as_str();
    let contract_id = repo
        .escrow_contract_id
        .as_deref()
        .ok_or_else(|| AppError::bad_request("No escrow deployed"))?;
    let resolver_pub = &state.config.dispute_resolver_stellar_public_key;
    let resolver_secret = &state.config.dispute_resolver_stellar_secret_key;

    let escrow_array = tw_fetch(
        state,
        &format!("/helper/get-escrow-by-contract-ids?contractIds[]={contract_id}"),
        Method::GET,
        None,
    )
    .await?;

    let is_dual_wallet = escrow_array
        .as_array()
        .and_then(|items| items.first())
        .and_then(|item| item.get("roles"))
        .and_then(|roles| roles.get("disputeResolver"))
        .and_then(|value| value.as_str())
        == Some(resolver_pub.as_str());

    let result = tw_fetch(
        state,
        "/escrow/multi-release/resolve-milestone-dispute",
        Method::POST,
        Some(json!({
            "disputeResolver": if is_dual_wallet { resolver_pub.clone() } else { platform_key.to_string() },
            "contractId": contract_id,
            "milestoneIndex": milestone_index.to_string(),
            "distributions": distributions,
        })),
    )
    .await;

    match result {
        Ok(response) => {
            let unsigned = response
                .get("unsignedTransaction")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    AppError::internal(
                        "resolve-milestone-dispute response is missing unsignedTransaction",
                    )
                })?;
            sign_and_send_transaction(
                state,
                unsigned,
                if is_dual_wallet {
                    Some(resolver_secret.as_str())
                } else {
                    None
                },
            )
            .await?;
            TrustlessWorkAPI::new(state.clone())
                .set_milestone_status(repo, milestone_index, MilestoneStatus::Resolved)
                .await?;
            Ok(())
        }
        Err(error) => {
            let message = error.to_string();
            if message.contains("already resolved") || message.contains("already released") {
                Ok(())
            } else {
                Err(error)
            }
        }
    }
}

pub async fn zero_milestone_on_chain(
    state: &AppState,
    repo: &Repo,
    milestone_index: i32,
) -> Result<(), AppError> {
    let platform_key = state.config.platform_stellar_public_key.as_str();
    let contract_id = repo
        .escrow_contract_id
        .as_deref()
        .ok_or_else(|| AppError::bad_request("No escrow deployed"))?;

    let escrow_array = tw_fetch(
        state,
        &format!("/helper/get-escrow-by-contract-ids?contractIds[]={contract_id}"),
        Method::GET,
        None,
    )
    .await?;

    let escrow_data = escrow_array
        .as_array()
        .and_then(|items| items.first())
        .cloned()
        .ok_or_else(|| AppError::internal("Escrow not found on-chain"))?;

    let mut new_milestones = escrow_data
        .get("milestones")
        .and_then(|value| value.as_array())
        .cloned()
        .unwrap_or_default();
    restore_released_milestone_evidence(&mut new_milestones);

    let index = milestone_index as usize;
    if index >= new_milestones.len() {
        return Ok(());
    }

    let mut milestone = new_milestones[index].clone();
    if let Some(obj) = milestone.as_object_mut() {
        obj.insert("amount".to_string(), json!(0));
        obj.insert("receiver".to_string(), json!(platform_key));
    }
    new_milestones[index] = milestone;

    let mut payload = strip_escrow_metadata(&escrow_data);
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("milestones".to_string(), json!(new_milestones));
    }

    let update_res = tw_fetch(
        state,
        "/escrow/multi-release/update-escrow",
        Method::PUT,
        Some(json!({
            "signer": platform_key,
            "contractId": contract_id,
            "escrow": payload,
        })),
    )
    .await?;

    if let Some(unsigned) = update_res
        .get("unsignedTransaction")
        .and_then(|value| value.as_str())
    {
        sign_and_send_transaction(state, unsigned, None).await?;
    }

    Ok(())
}

pub async fn reject_milestone_on_chain(
    state: &AppState,
    repo: &Repo,
    milestone_index: i32,
) -> Result<(), AppError> {
    set_milestone_status_on_chain(state, repo, milestone_index, MilestoneStatus::Rejected).await
}

pub async fn hold_milestone_on_chain(
    state: &AppState,
    repo: &Repo,
    milestone_index: i32,
) -> Result<(), AppError> {
    let contract_id = repo
        .escrow_contract_id
        .as_deref()
        .ok_or_else(|| AppError::bad_request("No escrow deployed"))?;
    dispute_milestone(
        state,
        contract_id,
        milestone_index,
        &state.config.platform_stellar_public_key,
    )
    .await?;
    set_milestone_status_on_chain(state, repo, milestone_index, MilestoneStatus::Disputed).await
}

pub async fn set_milestone_status_on_chain(
    state: &AppState,
    repo: &Repo,
    milestone_index: i32,
    status: MilestoneStatus,
) -> Result<(), AppError> {
    TrustlessWorkAPI::new(state.clone())
        .set_milestone_status(repo, milestone_index, status)
        .await
}

pub fn split_amounts(reward: Decimal, percentage: i32) -> (Decimal, Decimal) {
    let pct = Decimal::from(percentage);
    let hundred = Decimal::from(100);
    let contributor = (reward * pct / hundred).round_dp(7);
    let maintainer = (reward - contributor).round_dp(7);
    (contributor, maintainer)
}

pub async fn cancel_bounty_with_refund(
    state: &AppState,
    repo: &Repo,
    issue_id: uuid::Uuid,
    reward_amount: Decimal,
) -> Result<(), AppError> {
    crate::modules::bounty::repository::cancel_bounty_with_refund(
        state,
        repo,
        issue_id,
        Some(reward_amount),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_linked_issue_from_supported_closing_phrases() {
        assert_eq!(extract_issue_number(Some("Closes #42")), Some(42));
        assert_eq!(extract_issue_number(Some("fixes: # 17")), Some(17));
        assert_eq!(extract_issue_number(Some("related to #9")), None);
    }

    #[test]
    fn extracts_all_distinct_linked_issues() {
        assert_eq!(
            extract_issue_numbers(Some("Closes #42, fixes: # 17\nRESOLVES #8\nCloses #42")),
            vec![42, 17, 8]
        );
        assert!(extract_issue_numbers(None).is_empty());
        assert!(extract_issue_numbers(Some("related to #9")).is_empty());
        assert_eq!(
            extract_issue_numbers(Some("Closes #0, fixes #999999999999, resolves #17")),
            vec![17]
        );
        assert!(extract_issue_numbers(Some("Closes other/repo#42")).is_empty());
    }

    #[test]
    fn parses_positive_manual_amounts_only() {
        assert_eq!(
            extract_manual_amount(Some("@Trustless-OSS 12.50 USDC")),
            Some("12.50".parse().unwrap())
        );
        assert_eq!(extract_manual_amount(Some("@Trustless-OSS 0")), None);
        assert_eq!(extract_manual_amount(Some("@Trustless-OSS nope")), None);
    }

    #[test]
    fn recognizes_commands_case_insensitively() {
        assert_eq!(
            payout_request("@trustless-oss /WORK-COMPLETION 75"),
            Some(crate::modules::bounty::payout::PayoutRequest::Fixed(
                "75".parse().unwrap()
            ))
        );
        assert_eq!(
            payout_request("@trustless-oss pay 60%"),
            Some(crate::modules::bounty::payout::PayoutRequest::Percentage(
                "60".parse().unwrap()
            ))
        );
        assert!(is_reject_command("@Trustless-OSS /rejected"));
        assert!(is_reject_command("@trustless-oss invalid"));
        assert!(is_wallet_command("@Trustless-OSS /change-address"));
        assert!(is_wallet_command("@trustless-oss wallet"));
        assert!(is_help_command("@trustless-oss /HELP"));
        assert!(is_help_command("@trustless-oss help"));
        assert!(is_retry_command("@TRUSTLESS-OSS retry"));
    }

    #[test]
    fn splits_reward_without_losing_precision() {
        let reward: Decimal = "10.0000001".parse().unwrap();
        let (contributor, maintainer) = split_amounts(reward, 75);
        assert_eq!(contributor, "7.5000001".parse().unwrap());
        assert_eq!(maintainer, "2.5000000".parse().unwrap());
        assert_eq!(contributor + maintainer, reward);
    }

    #[test]
    fn detects_rejected_label_case_insensitively() {
        assert!(has_rejected_label(&[json!({ "name": "Rejected" })]));
        assert!(!has_rejected_label(&[json!({ "name": "rewarded" })]));
    }
}
