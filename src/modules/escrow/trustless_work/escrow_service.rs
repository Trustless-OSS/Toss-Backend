use reqwest::Method;
use rust_decimal::Decimal;
use serde_json::{json, Value};
use tracing::info;
use uuid::Uuid;

use crate::{
    error::AppError,
    infra::stellar::signer::sign_and_send_transaction,
    modules::{
        bounty::repository::update_issue_status,
        escrow::{
            milestone::MilestoneStatus,
            repository::{
                clear_repo_escrow, finalize_refund, update_repo_escrow_balance,
                update_repo_escrow_contract,
            },
            trustless_work::api_client::{decimal_json_number, tw_fetch},
        },
        repo::repository::get_repo_by_id,
    },
    shared::{
        constants::{BASIS_POINTS, TRUSTLESS_WORK_FEE_BPS},
        models::{Bounty, Repo},
    },
    state::AppState,
};

pub struct TrustlessWorkAPI {
    state: AppState,
}

impl TrustlessWorkAPI {
    pub fn new(state: AppState) -> Self {
        Self { state }
    }

    pub async fn deploy(&self, repo_id: Uuid, signed_xdr: &str) -> Result<String, AppError> {
        let result = self.submit_signed_transaction(signed_xdr).await?;
        let contract_id = result
            .get("contractId")
            .and_then(Value::as_str)
            .ok_or_else(|| AppError::internal("TrustlessWork response missing contractId"))?;

        update_repo_escrow_contract(&self.state, repo_id, contract_id).await?;
        Ok(contract_id.to_string())
    }

    pub async fn fund(
        &self,
        repo_id: Uuid,
        signed_xdr: &str,
        _funder_wallet: &str,
        funded_amount: Decimal,
    ) -> Result<Decimal, AppError> {
        self.submit_signed_transaction(signed_xdr).await?;

        let repo = get_repo_by_id(&self.state, repo_id)
            .await?
            .ok_or_else(|| AppError::not_found("Repo not found"))?;

        let contract_id = repo
            .escrow_contract_id
            .as_deref()
            .ok_or_else(|| AppError::bad_request("No escrow deployed"))?;
        let new_balance = self
            .wait_for_balance_after_fund(
                contract_id,
                repo.escrow_balance.unwrap_or(Decimal::ZERO),
                funded_amount,
            )
            .await?;
        update_repo_escrow_balance(&self.state, repo_id, new_balance, Some(repo.github_repo_id))
            .await?;

        Ok(new_balance)
    }

    pub async fn close(&self, repo_id: Uuid, signed_xdr: &str) -> Result<(), AppError> {
        self.submit_signed_transaction(signed_xdr).await?;
        clear_repo_escrow(&self.state, repo_id).await
    }

    pub async fn sync_balance(&self, repo: &Repo) -> Result<Decimal, AppError> {
        let contract_id = repo
            .escrow_contract_id
            .as_deref()
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| AppError::bad_request("No escrow deployed"))?;

        let on_chain_balance = self.current_balance(contract_id).await?;
        update_repo_escrow_balance(
            &self.state,
            repo.id,
            on_chain_balance,
            Some(repo.github_repo_id),
        )
        .await?;

        Ok(on_chain_balance)
    }

    pub async fn set_milestone_status(
        &self,
        repo: &Repo,
        milestone_index: i32,
        status: MilestoneStatus,
    ) -> Result<(), AppError> {
        let response = self
            .milestone_status_transaction(repo, milestone_index, status)
            .await?;
        self.sign_platform_transaction_if_present(&response).await
    }

    async fn milestone_status_transaction(
        &self,
        repo: &Repo,
        milestone_index: i32,
        status: MilestoneStatus,
    ) -> Result<Value, AppError> {
        let contract_id = repo
            .escrow_contract_id
            .as_deref()
            .ok_or_else(|| AppError::bad_request("No escrow deployed"))?;
        tw_fetch(
            &self.state,
            "/escrow/multi-release/change-milestone-status",
            Method::POST,
            Some(json!({
                "contractId": contract_id,
                "milestoneIndex": milestone_index.to_string(),
                "newStatus": status.as_str(),
                "newEvidence": "",
                "serviceProvider": self.state.config.platform_stellar_public_key,
            })),
        )
        .await
    }

    pub async fn push_milestone(
        &self,
        repo: &Repo,
        issue: &Bounty,
        payout_address: &str,
        payout_chain: &str,
    ) -> Result<i32, AppError> {
        let platform_key = self.state.config.platform_stellar_public_key.as_str();
        let contract_id = repo
            .escrow_contract_id
            .as_deref()
            .ok_or_else(|| AppError::bad_request("No escrow deployed"))?;
        let escrow_data = self.fetch_escrow(contract_id).await?;
        let mut current_milestones = escrow_data
            .get("milestones")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        restore_released_milestone_evidence(&mut current_milestones);
        let receiver = build_receiver(payout_chain, payout_address)?;
        if payout_chain.eq_ignore_ascii_case("stellar") {
            crate::infra::stellar::accounts::require_usdc_payout_account(
                &self.state,
                payout_address,
            )
            .await?;
        }
        let reward = issue.reward_amount.unwrap_or(Decimal::ZERO);
        let title = issue.title.as_deref().unwrap_or("");
        let mut milestone_data = json!({
            "description": format!("Issue #{}: {}", issue.github_issue_number, title),
            "amount": decimal_json_number(reward, "milestone amount")?,
            "status": MilestoneStatus::Pending.as_str(),
            "evidence": "",
            "flags": { "approved": false, "released": false, "disputed": false, "resolved": false },
            "receiver": receiver,
        });

        if let Some(milestone_index) =
            matching_milestone_index(&current_milestones, &milestone_data, issue.milestone_index)?
        {
            if issue.milestone_index != Some(milestone_index) {
                update_issue_status(&self.state, issue.id, "assigned", Some(milestone_index))
                    .await?;
            }
            info!(
                issue = issue.github_issue_number,
                milestone_index, "issue already exists on-chain; skipping escrow update"
            );
            return Ok(milestone_index);
        }

        // shortcut: omit new titles to reduce full-escrow event/return size; upgrade the contract when its 16 KiB output limit is reached.
        milestone_data["description"] = json!(format!("#{}", issue.github_issue_number));
        let mut milestones = current_milestones;
        let milestone_index = milestones.len() as i32;
        milestones.push(milestone_data);

        let mut payload = strip_escrow_metadata(&escrow_data);
        if let Some(object) = payload.as_object_mut() {
            object.insert("milestones".to_string(), json!(milestones));
        }

        let response = tw_fetch(
            &self.state,
            "/escrow/multi-release/update-escrow",
            Method::PUT,
            Some(json!({
                "signer": platform_key,
                "contractId": contract_id,
                "escrow": payload,
            })),
        )
        .await?;
        self.sign_platform_transaction(&response).await?;

        update_issue_status(&self.state, issue.id, "assigned", Some(milestone_index)).await?;
        info!(
            issue = issue.github_issue_number,
            milestone_index, "issue pushed on-chain"
        );
        Ok(milestone_index)
    }

    pub async fn release_milestone(&self, repo: &Repo, issue: &Bounty) -> Result<String, AppError> {
        let platform_key = self.state.config.platform_stellar_public_key.as_str();
        let contract_id = repo
            .escrow_contract_id
            .as_deref()
            .ok_or_else(|| AppError::bad_request("No escrow deployed"))?;
        let milestone_index = issue.milestone_index.ok_or_else(|| {
            AppError::bad_request(format!(
                "milestone_index is null for issue #{}",
                issue.github_issue_number
            ))
        })?;

        let reward = issue.reward_amount.unwrap_or(Decimal::ZERO);
        if reward == Decimal::ZERO {
            return Ok("success".to_string());
        }

        // let title = issue.title.as_deref().unwrap_or("");

        let mut state = self
            .require_milestone_state(contract_id, milestone_index)
            .await?;

        if state.released {
            info!(
                issue = issue.github_issue_number,
                milestone_index, "milestone already released on-chain; skipping payout"
            );
            return Ok("success".to_string());
        }

        if state.disputed && !state.resolved {
            return Err(AppError::bad_request(format!(
                "Milestone {milestone_index} on {contract_id} is disputed; resolve the dispute before release"
            )));
        }

        if let Some(receiver) = state.receiver.as_deref() {
            crate::infra::stellar::accounts::require_usdc_payout_account(&self.state, receiver)
                .await?;
        }

        let escrow_balance = self.current_balance(contract_id).await?;
        if escrow_balance <= Decimal::ZERO {
            return Err(AppError::bad_request(format!(
                "Escrow {contract_id} has balance 0; fund the escrow before releasing issue #{}",
                issue.github_issue_number
            )));
        }
        if let Some(amount) = state.amount {
            if escrow_balance < amount {
                return Err(AppError::bad_request(format!(
                    "Escrow balance {escrow_balance} USDC is below milestone amount {amount} USDC for issue #{}",
                    issue.github_issue_number
                )));
            }
        }

        let compact = format!("Issue #{}:", issue.github_issue_number);
        let evidence = if state.description.as_deref()
            == Some(format!("#{}", issue.github_issue_number).as_str())
        {
            "merged".to_string()
        } else {
            payout_evidence(
                &issue.github_issue_number.to_string(),
                if state.description.as_deref() == Some(compact.as_str()) {
                    None
                } else {
                    Some(issue.title.as_deref().unwrap_or(""))
                },
            )
        };

        // 1) Complete — TW approve requires a non-empty milestone status
        info!(
            issue = issue.github_issue_number,
            milestone_index, "TW step 1/3: complete milestone"
        );
        self.complete_milestone(
            contract_id,
            milestone_index,
            platform_key,
            &evidence,
            &state,
        )
        .await?;
        state = self
            .require_milestone_state(contract_id, milestone_index)
            .await?;
        if !state.is_completed() {
            return Err(AppError::internal(format!(
                "Milestone {milestone_index} on {contract_id} did not reach status=completed after change-milestone-status"
            )));
        }

        // 2) Approve — only after completed is confirmed on-chain
        info!(
            issue = issue.github_issue_number,
            milestone_index, "TW step 2/3: approve milestone"
        );
        self.approve_milestone(contract_id, milestone_index, platform_key, &state)
            .await?;
        state = self
            .require_milestone_state(contract_id, milestone_index)
            .await?;
        if !state.approved {
            return Err(AppError::internal(format!(
                "Milestone {milestone_index} on {contract_id} was not approved after approve-milestone"
            )));
        }

        if state.released {
            self.set_milestone_status(repo, milestone_index, MilestoneStatus::Paid)
                .await?;
            if let Err(error) = self.sync_balance(repo).await {
                tracing::warn!(%error, "failed to sync escrow balance after release");
            }
            return Ok("success".to_string());
        }

        // 3) Release — only after approved is confirmed on-chain
        info!(
            issue = issue.github_issue_number,
            milestone_index, "TW step 3/3: release milestone funds"
        );
        let tx_hash = self
            .release_milestone_funds(contract_id, milestone_index, platform_key)
            .await?;

        state = self
            .require_milestone_state(contract_id, milestone_index)
            .await?;
        if !state.released {
            return Err(AppError::internal(format!(
                "Milestone {milestone_index} on {contract_id} was not marked released after release-milestone-funds"
            )));
        }

        self.set_milestone_status(repo, milestone_index, MilestoneStatus::Paid)
            .await?;

        if let Err(error) = self.sync_balance(repo).await {
            tracing::warn!(%error, "failed to sync escrow balance after release");
        }

        Ok(tx_hash)
    }

    async fn require_milestone_state(
        &self,
        contract_id: &str,
        milestone_index: i32,
    ) -> Result<MilestoneChainState, AppError> {
        self.fetch_milestone_state(contract_id, milestone_index)
            .await?
            .ok_or_else(|| {
                AppError::bad_request(format!(
                    "milestone {milestone_index} does not exist on escrow {contract_id}"
                ))
            })
    }

    async fn complete_milestone(
        &self,
        contract_id: &str,
        milestone_index: i32,
        platform_key: &str,
        evidence: &str,
        state: &MilestoneChainState,
    ) -> Result<(), AppError> {
        if state.is_completed() {
            return Ok(());
        }

        let response = tw_fetch(
            &self.state,
            "/escrow/multi-release/change-milestone-status",
            Method::POST,
            Some(json!({
                "contractId": contract_id,
                "milestoneIndex": milestone_index.to_string(),
                "newStatus": MilestoneStatus::Completed.as_str(),
                "newEvidence": evidence,
                "serviceProvider": platform_key,
            })),
        )
        .await?;
        self.sign_platform_transaction(&response).await?;
        Ok(())
    }

    async fn approve_milestone(
        &self,
        contract_id: &str,
        milestone_index: i32,
        platform_key: &str,
        state: &MilestoneChainState,
    ) -> Result<(), AppError> {
        if state.approved {
            return Ok(());
        }

        match tw_fetch(
            &self.state,
            "/escrow/multi-release/approve-milestone",
            Method::POST,
            Some(json!({
                "approver": platform_key,
                "contractId": contract_id,
                "milestoneIndex": milestone_index.to_string(),
            })),
        )
        .await
        {
            Ok(response) => self.sign_platform_transaction(&response).await?,
            Err(error) => {
                if self
                    .require_milestone_state(contract_id, milestone_index)
                    .await?
                    .approved
                {
                    return Ok(());
                }
                return Err(error);
            }
        }

        Ok(())
    }

    async fn release_milestone_funds(
        &self,
        contract_id: &str,
        milestone_index: i32,
        platform_key: &str,
    ) -> Result<String, AppError> {
        match tw_fetch(
            &self.state,
            "/escrow/multi-release/release-milestone-funds",
            Method::POST,
            Some(json!({
                "releaseSigner": platform_key,
                "contractId": contract_id,
                "milestoneIndex": milestone_index.to_string(),
            })),
        )
        .await
        {
            Ok(response) => {
                let unsigned = unsigned_transaction(&response)?;
                let result = sign_and_send_transaction(&self.state, unsigned, None).await?;
                Ok(result
                    .get("hash")
                    .or_else(|| result.get("transactionHash"))
                    .and_then(Value::as_str)
                    .unwrap_or("success")
                    .to_string())
            }
            Err(error) => {
                if self
                    .require_milestone_state(contract_id, milestone_index)
                    .await?
                    .released
                {
                    Ok("success".to_string())
                } else if error.to_string().contains("Escrow not found") {
                    Err(AppError::bad_request(format!(
                        "Trustless Work could not release milestone {milestone_index} on {contract_id} \
                         (TW returned Escrow not found). Most often the milestone receiver account \
                         does not exist on Stellar or has no USDC trustline, or escrow balance is too low. \
                         TW detail: {error}"
                    )))
                } else {
                    Err(error)
                }
            }
        }
    }

    pub async fn fetch_milestone_state(
        &self,
        contract_id: &str,
        milestone_index: i32,
    ) -> Result<Option<MilestoneChainState>, AppError> {
        let escrow = self.fetch_escrow(contract_id).await?;
        let Some(milestone) =
            escrow
                .get("milestones")
                .and_then(Value::as_array)
                .and_then(|milestones| {
                    usize::try_from(milestone_index)
                        .ok()
                        .and_then(|index| milestones.get(index))
                })
        else {
            return Ok(None);
        };

        let flag = |name: &str| {
            milestone
                .get("flags")
                .and_then(|flags| flags.get(name))
                .and_then(Value::as_bool)
                .unwrap_or(false)
        };
        let status = milestone
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let status_released = status.eq_ignore_ascii_case("released");

        Ok(Some(MilestoneChainState {
            description: milestone
                .get("description")
                .and_then(Value::as_str)
                .map(str::to_owned),
            index: milestone_index,
            status,
            released: flag("released") || status_released,
            approved: flag("approved"),
            disputed: flag("disputed"),
            resolved: flag("resolved"),
            receiver: milestone
                .get("receiver")
                .and_then(Value::as_str)
                .map(str::to_string),
            amount: milestone.get("amount").and_then(decimal_from_value),
        }))
    }

    pub async fn refund(
        &self,
        repo: &Repo,
        maintainer_wallet: &str,
    ) -> Result<(Decimal, i64), AppError> {
        let (amount, issues) = self.refund_with_issues(repo, maintainer_wallet).await?;
        Ok((amount, issues.len() as i64))
    }

    pub(crate) async fn refund_with_issues(
        &self,
        repo: &Repo,
        maintainer_wallet: &str,
    ) -> Result<(Decimal, Vec<Bounty>), AppError> {
        let platform_key = self.state.config.platform_stellar_public_key.as_str();
        let contract_id = repo
            .escrow_contract_id
            .as_deref()
            .ok_or_else(|| AppError::not_found("Repo or escrow not found"))?;
        let resolver_public_key = self
            .state
            .config
            .dispute_resolver_stellar_public_key
            .clone();
        let resolver_secret_key = self
            .state
            .config
            .dispute_resolver_stellar_secret_key
            .clone();
        let (escrow_data, initial_balance) = tokio::try_join!(
            self.fetch_escrow(contract_id),
            self.current_balance(contract_id)
        )?;
        if escrow_data
            .get("trustline")
            .and_then(|trustline| trustline.get("address"))
            .and_then(Value::as_str)
            != Some(self.state.config.token_address.as_str())
        {
            return Err(AppError::bad_request(
                "Escrow token does not match the configured asset",
            ));
        }
        let milestones = refund_milestones(&escrow_data)?;
        let resolver = escrow_data
            .get("roles")
            .and_then(|roles| roles.get("disputeResolver"))
            .and_then(Value::as_str)
            .ok_or_else(|| AppError::internal("Escrow dispute resolver is missing"))?;
        let is_dual_wallet = if resolver == resolver_public_key {
            true
        } else if resolver == platform_key {
            false
        } else {
            return Err(AppError::bad_request(
                "Escrow dispute resolver does not match a configured signing wallet",
            ));
        };

        let mut total_refunded = Decimal::ZERO;
        let mut remaining_balance = initial_balance;

        if is_dual_wallet {
            for (index, milestone) in milestones.iter().enumerate() {
                if milestone_is_terminal(milestone) {
                    continue;
                }

                let milestone_amount = milestone
                    .get("amount")
                    .and_then(decimal_from_value)
                    .unwrap_or(Decimal::ZERO);
                if milestone_amount <= Decimal::ZERO {
                    return Err(AppError::bad_request(format!(
                        "Cannot resolve milestone {index}: its amount is not positive"
                    )));
                }

                remaining_balance = remaining_balance.min(self.current_balance(contract_id).await?);
                let distribution_amount = resolution_distribution_amount(
                    milestone_amount,
                    remaining_balance,
                    self.state.config.is_mainnet(),
                );
                if distribution_amount <= Decimal::ZERO {
                    return Err(AppError::bad_request(format!(
                        "Cannot resolve milestone {index}: escrow has no available balance"
                    )));
                }

                if !milestone_flag(milestone, "disputed") {
                    let dispute = tw_fetch(
                        &self.state,
                        "/escrow/multi-release/dispute-milestone",
                        Method::POST,
                        Some(json!({
                            "signer": platform_key,
                            "contractId": contract_id,
                            "milestoneIndex": index.to_string(),
                        })),
                    )
                    .await?;
                    self.sign_refund_transaction(&dispute, None).await?;
                }

                let resolve = tw_fetch(
                    &self.state,
                    "/escrow/multi-release/resolve-milestone-dispute",
                    Method::POST,
                    Some(json!({
                        "disputeResolver": resolver_public_key,
                        "contractId": contract_id,
                        "milestoneIndex": index.to_string(),
                        "distributions": [{
                            "address": maintainer_wallet,
                            "amount": decimal_json_number(distribution_amount, "distribution amount")?,
                        }],
                    })),
                )
                .await?;
                self.sign_refund_transaction(&resolve, Some(&resolver_secret_key))
                    .await?;
                let status = self
                    .milestone_status_transaction(repo, index as i32, MilestoneStatus::Refunded)
                    .await?;
                self.sign_refund_transaction(&status, None).await?;
                remaining_balance = (remaining_balance
                    - consumed_balance_amount(distribution_amount, self.state.config.is_mainnet()))
                .max(Decimal::ZERO);
                total_refunded += distribution_amount;
            }
        } else {
            let mut new_milestones: Vec<Value> = milestones
                .iter()
                .map(|milestone| {
                    if milestone_is_terminal(milestone) {
                        return milestone.clone();
                    }

                    json!({
                        "description": format!(
                            "Refund: {}",
                            milestone.get("description").and_then(Value::as_str).unwrap_or("")
                        ),
                        "amount": milestone.get("amount").cloned().unwrap_or(json!(0)),
                        "receiver": maintainer_wallet,
                        "status": MilestoneStatus::Pending.as_str(),
                        "evidence": milestone.get("evidence").cloned().unwrap_or(json!("")),
                        "flags": { "approved": false, "released": false, "disputed": false, "resolved": false },
                    })
                })
                .collect();
            restore_released_milestone_evidence(&mut new_milestones);

            let mut payload = strip_escrow_metadata(&escrow_data);
            if let Some(object) = payload.as_object_mut() {
                object.insert("milestones".to_string(), json!(new_milestones));
                object.insert("isActive".to_string(), json!(true));
            }
            let update = tw_fetch(
                &self.state,
                "/escrow/multi-release/update-escrow",
                Method::PUT,
                Some(json!({
                    "signer": platform_key,
                    "contractId": contract_id,
                    "escrow": payload,
                })),
            )
            .await?;
            self.sign_refund_transaction(&update, None).await?;

            for (index, (original, milestone)) in milestones.iter().zip(&new_milestones).enumerate()
            {
                if milestone_is_terminal(original) {
                    continue;
                }
                let amount = milestone
                    .get("amount")
                    .and_then(decimal_from_value)
                    .unwrap_or(Decimal::ZERO);

                for (path, body) in [
                    (
                        "/escrow/multi-release/approve-milestone",
                        json!({
                            "approver": platform_key,
                            "contractId": contract_id,
                            "milestoneIndex": index.to_string(),
                        }),
                    ),
                    (
                        "/escrow/multi-release/release-milestone-funds",
                        json!({
                            "releaseSigner": platform_key,
                            "contractId": contract_id,
                            "milestoneIndex": index.to_string(),
                        }),
                    ),
                ] {
                    let response = tw_fetch(&self.state, path, Method::POST, Some(body)).await?;
                    self.sign_refund_transaction(&response, None).await?;
                }
                total_refunded += amount;
                let status = self
                    .milestone_status_transaction(repo, index as i32, MilestoneStatus::Refunded)
                    .await?;
                self.sign_refund_transaction(&status, None).await?;
            }
        }

        let observed_balance = self.current_balance(contract_id).await?;
        let current_balance = if is_dual_wallet {
            remaining_balance.min(observed_balance)
        } else {
            observed_balance
        };
        if current_balance > Decimal::ZERO {
            let distribution_amount = resolution_distribution_amount(
                current_balance,
                current_balance,
                self.state.config.is_mainnet(),
            );
            let withdrawal = tw_fetch(
                &self.state,
                "/escrow/multi-release/withdraw-remaining-funds",
                Method::POST,
                Some(json!({
                    "contractId": contract_id,
                    "disputeResolver": if is_dual_wallet { resolver_public_key.clone() } else { platform_key.to_string() },
                    "distributions": [{
                        "address": maintainer_wallet,
                        "amount": decimal_json_number(distribution_amount, "distribution amount")?,
                    }],
                })),
            )
            .await?;
            self.sign_refund_transaction(
                &withdrawal,
                if is_dual_wallet {
                    Some(&resolver_secret_key)
                } else {
                    None
                },
            )
            .await?;
            total_refunded += distribution_amount;
        }

        let issues =
            crate::modules::bounty::repository::list_issues_to_cancel(&self.state, repo.id).await?;
        let issues = finalize_refund(&self.state, repo, issues).await?;

        Ok((total_refunded, issues))
    }

    async fn sign_refund_transaction(
        &self,
        response: &Value,
        secret: Option<&str>,
    ) -> Result<(), AppError> {
        let result =
            sign_and_send_transaction(&self.state, unsigned_transaction(response)?, secret).await?;
        require_successful_refund_submission(&result)
    }

    async fn submit_signed_transaction(&self, signed_xdr: &str) -> Result<Value, AppError> {
        tw_fetch(
            &self.state,
            "/helper/send-transaction",
            Method::POST,
            Some(json!({ "signedXdr": signed_xdr })),
        )
        .await
    }

    async fn fetch_escrow(&self, contract_id: &str) -> Result<Value, AppError> {
        let response = tw_fetch(
            &self.state,
            &format!("/helper/get-escrow-by-contract-ids?contractIds[]={contract_id}"),
            Method::GET,
            None,
        )
        .await?;

        response
            .as_array()
            .and_then(|items| items.first())
            .cloned()
            .ok_or_else(|| AppError::internal(format!("Escrow not found: {contract_id}")))
    }

    async fn sign_platform_transaction(&self, response: &Value) -> Result<(), AppError> {
        sign_and_send_transaction(&self.state, unsigned_transaction(response)?, None).await?;
        Ok(())
    }

    async fn sign_platform_transaction_if_present(&self, response: &Value) -> Result<(), AppError> {
        let Some(unsigned) = response.get("unsignedTransaction").and_then(Value::as_str) else {
            return Ok(());
        };

        sign_and_send_transaction(&self.state, unsigned, None).await?;
        Ok(())
    }

    pub async fn current_balance(&self, contract_id: &str) -> Result<Decimal, AppError> {
        let contract_id = contract_id.trim();
        if contract_id.is_empty() {
            return Err(AppError::bad_request("Escrow contract id is empty"));
        }

        let response = tw_fetch(
            &self.state,
            &format!("/helper/get-multiple-escrow-balance?addresses[]={contract_id}"),
            Method::GET,
            None,
        )
        .await?;

        response
            .as_array()
            .and_then(|items| items.first())
            .and_then(|item| item.get("balance"))
            .and_then(decimal_from_value)
            .ok_or_else(|| {
                AppError::internal(format!(
                    "TrustlessWork get-multiple-escrow-balance missing balance for {contract_id}"
                ))
            })
    }

    async fn wait_for_balance_after_fund(
        &self,
        contract_id: &str,
        previous_balance: Decimal,
        funded_amount: Decimal,
    ) -> Result<Decimal, AppError> {
        let expected = (previous_balance + funded_amount).max(Decimal::ZERO);
        let mut last = previous_balance;

        for attempt in 0..10u32 {
            if attempt > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(
                    350 + u64::from(attempt) * 150,
                ))
                .await;
            }
            last = self.current_balance(contract_id).await?;
            if last > previous_balance || last >= expected {
                return Ok(last);
            }
        }

        if last <= previous_balance {
            tracing::warn!(
                %contract_id,
                %previous_balance,
                %funded_amount,
                %last,
                "TW balance still flat after fund; applying funded amount locally"
            );
            return Ok(expected);
        }

        Ok(last)
    }
}

#[derive(Debug, Clone)]
pub struct MilestoneChainState {
    pub description: Option<String>,
    pub index: i32,
    pub status: String,
    pub released: bool,
    pub approved: bool,
    pub disputed: bool,
    pub resolved: bool,
    pub receiver: Option<String>,
    pub amount: Option<Decimal>,
}

impl MilestoneChainState {
    fn is_completed(&self) -> bool {
        self.status.eq_ignore_ascii_case("completed")
            || self.status.eq_ignore_ascii_case("released")
            || self.released
    }
}

fn unsigned_transaction(response: &Value) -> Result<&str, AppError> {
    response
        .get("unsignedTransaction")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| AppError::internal("TrustlessWork response missing unsignedTransaction"))
}

fn require_successful_refund_submission(response: &Value) -> Result<(), AppError> {
    match response.get("status").and_then(Value::as_str) {
        Some(status) if status.eq_ignore_ascii_case("success") => Ok(()),
        _ => Err(AppError::internal(
            "Trustless Work did not report a successful refund submission; reconcile its status before retrying",
        )),
    }
}

fn milestone_flag(milestone: &Value, name: &str) -> bool {
    milestone
        .get("flags")
        .and_then(|flags| flags.get(name))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn milestone_is_terminal(milestone: &Value) -> bool {
    milestone_flag(milestone, "released") || milestone_flag(milestone, "resolved")
}

fn refund_milestones(escrow: &Value) -> Result<Vec<Value>, AppError> {
    let milestones = escrow
        .get("milestones")
        .and_then(Value::as_array)
        .ok_or_else(|| AppError::internal("Escrow milestone data is missing"))?;
    for (index, milestone) in milestones.iter().enumerate() {
        for flag in ["released", "resolved", "disputed"] {
            if milestone
                .get("flags")
                .and_then(|flags| flags.get(flag))
                .and_then(Value::as_bool)
                .is_none()
            {
                return Err(AppError::internal(format!(
                    "Escrow milestone {index} is missing the {flag} flag"
                )));
            }
        }
        if !milestone_is_terminal(milestone)
            && !milestone
                .get("amount")
                .and_then(decimal_from_value)
                .is_some_and(|amount| amount > Decimal::ZERO)
        {
            return Err(AppError::bad_request(format!(
                "Cannot resolve milestone {index}: its amount is not positive"
            )));
        }
    }
    Ok(milestones.clone())
}

fn build_receiver(payout_chain: &str, payout_address: &str) -> Result<Value, AppError> {
    if payout_address.trim().is_empty() {
        return Err(AppError::bad_request("Payout address cannot be empty"));
    }

    if payout_chain.eq_ignore_ascii_case("stellar") {
        return Ok(json!(payout_address));
    }

    Err(AppError::bad_request(format!(
        "Trustless Work multi-release escrows currently support Stellar payout addresses only; unsupported payout chain: {payout_chain}"
    )))
}

pub(crate) fn strip_escrow_metadata(escrow_data: &Value) -> Value {
    let mut payload = escrow_data.clone();
    if let Some(object) = payload.as_object_mut() {
        for key in [
            "type",
            "createdAt",
            "updatedAt",
            "balance",
            "inconsistencies",
            "contractBaseId",
            "receiverMemo",
            "contractId",
            "signer",
        ] {
            object.remove(key);
        }
    }
    payload
}

fn payout_evidence(issue: &str, title: Option<&str>) -> String {
    match title {
        Some(title) => format!("Trustless-OSS automatic payout: GitHub issue #{issue} closed after merged PR ({title})"),
        None => format!("GitHub issue #{issue} merged"),
    }
}

pub(crate) fn restore_released_milestone_evidence(milestones: &mut [Value]) {
    for milestone in milestones {
        let released = milestone
            .get("flags")
            .and_then(|flags| flags.get("released"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let evidence_is_blank = milestone
            .get("evidence")
            .and_then(Value::as_str)
            .is_some_and(|evidence| evidence.is_empty());
        if !released || !evidence_is_blank {
            continue;
        }

        if milestone
            .get("description")
            .and_then(Value::as_str)
            .and_then(|description| description.strip_prefix('#'))
            .is_some_and(|issue| issue.parse::<i32>().is_ok())
        {
            milestone["evidence"] = json!("merged");
            continue;
        }

        let Some((issue, title)) = milestone
            .get("description")
            .and_then(Value::as_str)
            .and_then(|description| description.strip_prefix("Issue #"))
            .and_then(|description| description.split_once(':'))
        else {
            continue;
        };
        if issue.parse::<i32>().is_err() {
            continue;
        }
        // shortcut: assumes the title did not change between push and payout, read contract state directly when RPC support exists.
        let title = if title.is_empty() {
            None
        } else if let Some(title) = title.strip_prefix(' ') {
            Some(title)
        } else {
            continue;
        };
        let evidence = payout_evidence(issue, title);

        if let Some(object) = milestone.as_object_mut() {
            object.insert("evidence".to_string(), json!(evidence));
        }
    }
}

fn matching_milestone_index(
    milestones: &[Value],
    expected: &Value,
    stored_index: Option<i32>,
) -> Result<Option<i32>, AppError> {
    if let Some(index) = stored_index {
        let index = usize::try_from(index)
            .ok()
            .filter(|index| *index < milestones.len())
            .ok_or_else(|| AppError::bad_request("Stored escrow milestone is missing on-chain"))?;
        if milestone_terms_match(&milestones[index], expected) {
            return Ok(Some(index as i32));
        }
        return Err(AppError::bad_request(
            "Stored escrow milestone terms differ from this bounty; manual reconciliation is required",
        ));
    }

    let expected_identity = milestone_identity(expected)
        .ok_or_else(|| AppError::internal("Generated escrow milestone description is invalid"))?;
    let mut matches = milestones
        .iter()
        .enumerate()
        .filter(|(_, milestone)| milestone_identity(milestone) == Some(expected_identity));
    let first = matches.next();
    if first.is_some() && matches.next().is_some() {
        return Err(AppError::bad_request(
            "Multiple escrow milestones exist for this bounty; manual reconciliation is required",
        ));
    }
    match first {
        Some((index, milestone)) if milestone_terms_match(milestone, expected) => {
            Ok(Some(index as i32))
        }
        Some(_) => Err(AppError::bad_request(
            "Escrow milestone terms differ from this bounty; manual reconciliation is required",
        )),
        None => Ok(None),
    }
}

fn milestone_identity(milestone: &Value) -> Option<&str> {
    milestone
        .get("description")
        .and_then(Value::as_str)
        .and_then(|description| {
            description.strip_prefix('#').or_else(|| {
                description
                    .strip_prefix("Issue #")
                    .and_then(|description| description.split_once(':'))
                    .map(|(issue, _)| issue)
            })
        })
        .filter(|issue| issue.parse::<i32>().is_ok())
}

fn milestone_terms_match(actual: &Value, expected: &Value) -> bool {
    let compact_match = milestone_identity(expected).is_some_and(|identity| {
        let description = actual.get("description").and_then(Value::as_str);
        description == Some(format!("Issue #{identity}:").as_str())
            || description == Some(format!("#{identity}").as_str())
    });
    (actual.get("description") == expected.get("description") || compact_match)
        && actual.get("receiver") == expected.get("receiver")
        && actual
            .get("amount")
            .and_then(decimal_from_value)
            .zip(expected.get("amount").and_then(decimal_from_value))
            .is_some_and(|(actual, expected)| actual == expected)
}

fn decimal_from_value(value: &Value) -> Option<Decimal> {
    match value {
        Value::Number(number) => number.to_string().parse().ok(),
        Value::String(string) => string.parse().ok(),
        _ => None,
    }
}

fn resolution_distribution_amount(
    milestone_amount: Decimal,
    current_balance: Decimal,
    is_mainnet: bool,
) -> Decimal {
    let available = current_balance.max(Decimal::ZERO);
    let target = milestone_amount.min(available).max(Decimal::ZERO);
    if !is_mainnet {
        return target.round_dp(7);
    }

    let fee_multiplier =
        Decimal::from(BASIS_POINTS - TRUSTLESS_WORK_FEE_BPS) / Decimal::from(BASIS_POINTS);
    (target * fee_multiplier).round_dp(7)
}

fn consumed_balance_amount(distribution_amount: Decimal, is_mainnet: bool) -> Decimal {
    if !is_mainnet {
        return distribution_amount;
    }

    let fee_multiplier =
        Decimal::from(BASIS_POINTS - TRUSTLESS_WORK_FEE_BPS) / Decimal::from(BASIS_POINTS);
    (distribution_amount / fee_multiplier).round_dp(7)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::escrow::trustless_work::api_client::decimal_json_number;

    #[test]
    fn refund_requires_unsigned_xdr_and_successful_submission() {
        assert!(unsigned_transaction(&json!({})).is_err());
        assert!(unsigned_transaction(&json!({"unsignedTransaction":"  "})).is_err());
        assert!(unsigned_transaction(&json!({"unsignedTransaction":"xdr"})).is_ok());
        assert!(require_successful_refund_submission(&json!({"status":"SUCCESS"})).is_ok());
        for result in [
            json!({}),
            json!({"status":"ERROR"}),
            json!({"status":"PENDING"}),
        ] {
            assert!(require_successful_refund_submission(&result).is_err());
        }
    }

    #[test]
    fn refund_rejects_missing_flags_and_nonpositive_active_amounts() {
        assert!(refund_milestones(&json!({})).is_err());
        assert!(refund_milestones(&json!({"milestones":[{"amount":1}]})).is_err());
        let flags = json!({"released":false,"resolved":false,"disputed":false});
        assert!(refund_milestones(&json!({"milestones":[{"amount":0,"flags":flags}]})).is_err());
        assert!(refund_milestones(&json!({"milestones":[{"amount":1,"flags":flags}]})).is_ok());
        assert!(refund_milestones(&json!({"milestones":[{"amount":0,"flags":{"released":true,"resolved":false,"disputed":false}}]})).is_ok());
    }

    #[test]
    fn decimal_json_number_serializes_as_number() {
        let value = decimal_json_number(Decimal::new(125, 1), "amount").unwrap();

        assert!(value.is_number());
        assert_eq!(value, json!(12.5));
    }

    #[test]
    fn stellar_milestone_receiver_is_a_plain_address() {
        let address = "GCPZCXSEWARYFZAJQEAJORUHZNGJNMQCDYYCDTYTUDD65H4TKKDF65HS";

        assert_eq!(build_receiver("stellar", address).unwrap(), json!(address));
    }

    #[test]
    fn non_stellar_milestone_receiver_is_rejected_before_api_call() {
        let error = build_receiver("base", "0x1234").unwrap_err();

        assert!(matches!(error, AppError::BadRequest { .. }));
        assert!(error.to_string().contains("Stellar payout addresses only"));
    }

    #[test]
    fn update_payload_removes_indexer_metadata_but_keeps_active_state() {
        let payload = strip_escrow_metadata(&json!({
            "contractId": "C123",
            "signer": "G123",
            "balance": 10,
            "type": "multi-release",
            "createdAt": "now",
            "updatedAt": "now",
            "inconsistencies": [],
            "contractBaseId": "base",
            "receiverMemo": 12,
            "isActive": true,
            "title": "Escrow",
        }));

        assert_eq!(payload, json!({ "isActive": true, "title": "Escrow" }));
    }

    #[test]
    fn repeated_milestone_push_reuses_matching_on_chain_entry() {
        let milestones = vec![json!({
            "description": "Issue #7: Fix retry",
            "amount": "12.50",
            "status": "completed",
            "evidence": "proof",
            "flags": { "approved": true },
            "receiver": "G123",
        })];
        let expected = json!({
            "description": "Issue #7: Fix retry",
            "amount": 12.5,
            "status": "pending",
            "evidence": "",
            "flags": { "approved": false },
            "receiver": "G123",
        });

        assert_eq!(
            matching_milestone_index(&milestones, &expected, None).unwrap(),
            Some(0)
        );
        assert_eq!(
            milestones[0].get("evidence").and_then(Value::as_str),
            Some("proof")
        );
    }

    #[test]
    fn update_payload_restores_evidence_missing_from_indexer() {
        let mut milestones = vec![
            json!({
                "description": "Issue #681: fix liquidation",
                "status": "PAID",
                "evidence": "",
                "flags": { "released": true },
            }),
            json!({
                "description": "Issue #680: keep supplied evidence",
                "evidence": "custom",
                "flags": { "released": true },
            }),
            json!({
                "description": "Issue #678: pending work",
                "evidence": "",
                "flags": { "released": false },
            }),
        ];
        restore_released_milestone_evidence(&mut milestones);

        assert_eq!(
            milestones[0]["evidence"],
            json!("Trustless-OSS automatic payout: GitHub issue #681 closed after merged PR (fix liquidation)")
        );
        assert_eq!(milestones[1]["evidence"], json!("custom"));
        assert_eq!(milestones[2]["evidence"], json!(""));
    }

    #[test]
    fn repeated_milestone_push_rejects_changed_terms() {
        let milestones = vec![json!({
            "description": "Issue #7: Fix retry",
            "amount": 12.5,
            "receiver": "G123",
        })];

        for expected in [
            json!({ "description": "Issue #7: Changed title", "amount": 12.5, "receiver": "G123" }),
            json!({ "description": "Issue #7: Fix retry", "amount": 13, "receiver": "G123" }),
            json!({ "description": "Issue #7: Fix retry", "amount": 12.5, "receiver": "G456" }),
        ] {
            assert!(matching_milestone_index(&milestones, &expected, Some(0)).is_err());
            assert!(matching_milestone_index(&milestones, &expected, None).is_err());
        }
    }

    #[test]
    fn compact_milestones_reconcile_without_weakening_payment_terms() {
        for description in ["Issue #683:", "#683"] {
            let existing = json!({ "description": description, "amount": 10, "receiver": "G123" });
            let expected = json!({ "description": "Issue #683: Full GitHub title", "amount": 10, "receiver": "G123" });
            for stored in [None, Some(0)] {
                assert_eq!(
                    matching_milestone_index(&[existing.clone()], &expected, stored).unwrap(),
                    Some(0)
                );
                for field in ["amount", "receiver"] {
                    let mut changed = expected.clone();
                    changed[field] = json!("different");
                    assert!(
                        matching_milestone_index(&[existing.clone()], &changed, stored).is_err()
                    );
                }
            }
            let other =
                json!({"description": "Issue #684: Other issue", "amount": 10, "receiver": "G123"});
            assert!(!milestone_terms_match(&existing, &other));
            assert!(
                matching_milestone_index(&[existing.clone(), existing], &expected, None).is_err()
            );
        }
    }

    #[test]
    fn compact_payout_evidence_can_be_restored_without_a_title() {
        let mut milestones = vec![json!({
            "description": "Issue #683:", "evidence": "", "flags": {"released": true}
        })];
        restore_released_milestone_evidence(&mut milestones);
        assert_eq!(milestones[0]["evidence"], payout_evidence("683", None));
        assert_eq!(milestones[0]["evidence"], "GitHub issue #683 merged");
    }

    #[test]
    fn minimal_evidence_restoration_preserves_existing_and_pending_entries() {
        let mut milestones = vec![
            json!({"description": "#683", "evidence": "", "flags": {"released": true}}),
            json!({"description": "#684", "evidence": "proof", "flags": {"released": true}}),
            json!({"description": "#685", "evidence": "", "flags": {"released": false}}),
            json!({"description": "#invalid", "evidence": "", "flags": {"released": true}}),
        ];
        restore_released_milestone_evidence(&mut milestones);
        assert_eq!(milestones[0]["evidence"], "merged");
        assert_eq!(milestones[1]["evidence"], "proof");
        assert_eq!(milestones[2]["evidence"], "");
        assert_eq!(milestones[3]["evidence"], "");
        let expected =
            json!({"description": "Issue #683: title", "amount": 10, "receiver": "G123"});
        let legacy = json!({"description": "Issue #683:", "amount": 10, "receiver": "G123"});
        let minimal = json!({"description": "#683", "amount": 10, "receiver": "G123"});
        assert!(matching_milestone_index(&[legacy, minimal], &expected, None).is_err());
    }

    #[test]
    fn caps_resolution_at_live_balance() {
        assert_eq!(
            resolution_distribution_amount(Decimal::new(10001, 2), Decimal::from(100), false),
            Decimal::from(100)
        );
    }

    #[test]
    fn subtracts_mainnet_protocol_fee_from_resolution() {
        assert_eq!(
            resolution_distribution_amount(Decimal::from(100), Decimal::from(100), true),
            Decimal::new(997, 1)
        );
    }

    #[test]
    fn completed_status_covers_completed_and_released() {
        let completed = MilestoneChainState {
            description: None,
            index: 1,
            status: "completed".into(),
            released: false,
            approved: false,
            disputed: false,
            resolved: false,
            receiver: None,
            amount: None,
        };
        let released = MilestoneChainState {
            description: None,
            index: 1,
            status: "pending".into(),
            released: true,
            approved: true,
            disputed: false,
            resolved: false,
            receiver: None,
            amount: None,
        };
        let pending = MilestoneChainState {
            description: None,
            index: 1,
            status: "pending".into(),
            released: false,
            approved: false,
            disputed: false,
            resolved: false,
            receiver: None,
            amount: None,
        };

        assert!(completed.is_completed());
        assert!(released.is_completed());
        assert!(!pending.is_completed());
    }
}
