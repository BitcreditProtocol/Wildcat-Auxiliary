use bcr_common::{
    client::admin::quote::Client as QuoteClient,
    core::{NodeId, amount::Amount},
    wire::quotes::{InfoReply, InfoReplyDiscriminants, ListParam, UpdateQuoteResponse},
};
use std::collections::{HashMap, VecDeque};

type TStamp = time::OffsetDateTime;

#[derive(Clone, Debug, serde::Deserialize)]
pub struct AppConfig {
    pub quotes_url: url::Url,
    pub sleep_secs: u64,
    pub retention_period_secs: i64,
    pub max_requests_per_retention_period: usize,
    pub max_bill_offer_sum: u64,
    pub discount_percent: u64,
}

pub async fn main_loop(
    cfg: AppConfig,
    cancel: tokio_util::sync::CancellationToken,
) -> Result<(), Box<dyn std::error::Error>> {
    let AppConfig {
        quotes_url,
        sleep_secs,
        retention_period_secs,
        max_requests_per_retention_period,
        max_bill_offer_sum,
        discount_percent,
    } = cfg;

    let quote_client = QuoteClient::new(quotes_url);

    let sleep = tokio::time::Duration::from_secs(sleep_secs);
    let retention_period = time::Duration::seconds(retention_period_secs);

    // sliding window activity log for holders
    let mut activity_log: HashMap<NodeId, VecDeque<TStamp>> = HashMap::new();

    loop {
        // find pending quotes
        let list_param = ListParam {
            status: Some(InfoReplyDiscriminants::Pending),
            ..Default::default()
        };
        let pending_quotes = quote_client.list(list_param).await?.quotes;

        for pending_quote in pending_quotes.iter() {
            let quote = match quote_client.lookup(pending_quote.id).await {
                Ok(q) => q,
                Err(e) => {
                    tracing::error!("Failed to lookup quote {}: {e}", pending_quote.id);
                    continue;
                }
            };
            let InfoReply::Pending {
                bill, submitted, ..
            } = quote
            else {
                tracing::warn!("Unexpected quote status: id: {:?}", quote);
                continue;
            };

            if bill.sum.amount > max_bill_offer_sum {
                continue;
            }

            // validate activity period
            let holder = bill.endorsees.last().unwrap_or(&bill.payee).node_id();
            let last_requests = activity_log.entry(holder).or_default();

            // remove timestamps outside the window
            evict_expired(last_requests, submitted, retention_period);

            // if holder did more requests in the last $retention_period than we allow, deny to avoid spam
            if last_requests.len() >= max_requests_per_retention_period {
                if let Err(e) = quote_client.deny(pending_quote.id).await {
                    tracing::error!("Failed to deny quote {}: {e}", pending_quote.id,);
                };
                continue;
            }

            last_requests.push_back(submitted);

            // offer the quote
            let discounted = discount_amount(bill.sum.amount, discount_percent, bill.maturity_date);
            let offer = match quote_client.offer(pending_quote.id, discounted, None).await {
                Ok(o) => o,
                Err(e) => {
                    tracing::error!("Failed to offer quote {}: {e}", pending_quote.id,);
                    continue;
                }
            };
            match offer {
                UpdateQuoteResponse::Denied => {
                    tracing::warn!("Offer for quote {} was denied", pending_quote.id);
                }
                UpdateQuoteResponse::Offered { discounted, .. } => {
                    let offered_amount = Amount {
                        amount: discounted,
                        unit: bill.sum.unit,
                    };
                    let unit = offered_amount.unit.to_string().to_uppercase();
                    match offered_amount.to_decimal() {
                        Ok(amount) => {
                            tracing::info!(
                                "Created an offer for quote {} for {} {}",
                                pending_quote.id,
                                amount,
                                unit,
                            );
                        }
                        Err(e) => {
                            tracing::warn!(
                                "Created an offer for quote {} for {} {} (minor units, formatting failed: {})",
                                pending_quote.id,
                                discounted,
                                unit,
                                e,
                            );
                        }
                    }
                }
            }
        }

        tokio::select! {
            _ = cancel.cancelled() => {
                tracing::info!("Cancellation requested, exiting main loop.");
                break;
            },
            _ = tokio::time::sleep(sleep) => {
                tracing::info!("Waiting for the next iteration...");
            }
        }
    }

    Ok(())
}

// drop oldest-first timestamps whose age at `now` is beyond `retention_period`
fn evict_expired(log: &mut VecDeque<TStamp>, now: TStamp, retention_period: time::Duration) {
    while let Some(front) = log.front() {
        if now - *front > retention_period {
            log.pop_front();
        } else {
            break;
        }
    }
}

// Act/360 helper to calculate discounted sum
pub fn discount_amount(sum: u64, discount_percent: u64, maturity_date: time::Date) -> u64 {
    if discount_percent == 0 {
        return sum;
    }
    let discount_percent = discount_percent.clamp(0, 99);
    let days = (maturity_date - time::OffsetDateTime::now_utc().date())
        .whole_days()
        .clamp(1, 360) as u64;
    let fee = (sum * discount_percent * days / 100 / 360).max(1); // at least 1 sat
    if sum > fee { sum - fee } else { sum }
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::Duration;

    #[test]
    fn evicts_only_timestamps_older_than_retention() {
        let now = time::OffsetDateTime::now_utc();
        let retention = Duration::seconds(60);
        let mut log: VecDeque<TStamp> = [120, 61, 60, 30, 0]
            .map(|s| now - Duration::seconds(s))
            .into();
        evict_expired(&mut log, now, retention);
        assert_eq!(log.len(), 3);
        assert_eq!(*log.front().unwrap(), now - retention);
    }

    #[test]
    fn eviction_drains_log_after_retention_elapses() {
        let now = time::OffsetDateTime::now_utc();
        let retention = Duration::seconds(60);
        let mut log: VecDeque<TStamp> = (0..5).rev().map(|s| now - Duration::seconds(s)).collect();
        evict_expired(&mut log, now, retention);
        assert_eq!(log.len(), 5);
        evict_expired(&mut log, now + retention + Duration::seconds(1), retention);
        assert!(log.is_empty());
    }

    #[test]
    fn returns_sum_when_discount_percent_is_zero() {
        let maturity_date = time::OffsetDateTime::now_utc().date() + Duration::days(180);
        assert_eq!(discount_amount(100_000, 0, maturity_date), 100_000);
    }

    #[test]
    fn calculates_half_year_discount() {
        let maturity_date = time::OffsetDateTime::now_utc().date() + Duration::days(180);
        assert_eq!(discount_amount(100_000, 10, maturity_date), 95_000);
    }

    #[test]
    fn clamps_maturity_to_360_days() {
        let maturity_date = time::OffsetDateTime::now_utc().date() + Duration::days(720);
        assert_eq!(discount_amount(100_000, 10, maturity_date), 90_000);
    }

    #[test]
    fn clamps_past_maturity_to_one_day() {
        let maturity_date = time::OffsetDateTime::now_utc().date() - Duration::days(30);
        assert_eq!(discount_amount(360_000, 10, maturity_date), 359_900);
    }

    #[test]
    fn clamps_maturity_and_percent() {
        let maturity_date = time::OffsetDateTime::now_utc().date() + Duration::days(720);
        assert_eq!(discount_amount(360_000, 150, maturity_date), 3600);
    }

    #[test]
    fn one_day() {
        let maturity_date = time::OffsetDateTime::now_utc().date() + Duration::days(1);
        assert_eq!(discount_amount(360_000, 10, maturity_date), 359_900);
    }

    #[test]
    fn returns_at_least_one_sat_fee() {
        let maturity_date = time::OffsetDateTime::now_utc().date() + Duration::days(1);
        assert_eq!(discount_amount(0, 4, maturity_date), 0);
        assert_eq!(discount_amount(1, 4, maturity_date), 1);
        assert_eq!(discount_amount(2, 4, maturity_date), 1);
        assert_eq!(discount_amount(100, 4, maturity_date), 99);
        assert_eq!(discount_amount(1000, 4, maturity_date), 999);
    }
}
