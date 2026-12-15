//! Test-client for testing the shared-bill endpoints using pre-created fixtures
//!
//! To record data for this, in E-Bill, use the running ebill-service's nodeId as defaultMintNodeId
//! Then, add this snippet in `enquire_mint_quote` after the shared bill is created:
//! ```rust
//!        if let Ok(directory) = std::env::var("EBILL_TEST_SHARE_DIR") {
//!            let path =
//!                std::path::Path::new(&directory).join(format!("{}.json", shared_bill.bill_id));
//!
//!            match serde_json::to_vec_pretty(&shared_bill) {
//!                Ok(data) => {
//!                    if let Err(e) = std::fs::write(&path, data) {
//!                        log::warn!("Could not export test share: {e}");
//!                    } else {
//!                        log::info!("Exported test share to {}", path.display(),);
//!                    }
//!                }
//!                Err(e) => {
//!                    log::warn!("Could not serialize test share: {e}");
//!                }
//!            }
//!        }
//! ```
//! Set `EBILL_TEST_SHARE_DIR` to a writable directory
//! Run the E-Bill app, create a bill, accept it and call `request to mint`
//! This will write the shared bill as a JSON to the given folder
//! Check out the `test_data` folder in this repository for examples
//!
//! Then you can run it using e.g.
//! `just run-shared-ebill-client validate ./test_data/bill_usd_v2.json 9000 usd`
//! `just run-shared-ebill-client history ./test_data/bill_usd_v2.json`

use bcr_common::{
    client::ebill::Client as EbillClient,
    core::amount::Amount,
    ecash::CurrencyUnit,
    wire::quotes::{SharedBill, SharedBillData},
};
use serde::Serialize;
use std::{error::Error, path::Path};
use url::Url;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [base, command] if command == "identity" => {
            let client = EbillClient::new(Url::parse(base)?);

            let identity = client.get_identity().await?;

            println!("{}", serde_json::to_string_pretty(&identity)?,);
        }
        [base, command, file, amount, unit] if command == "validate" => {
            let client = EbillClient::new(Url::parse(base)?);

            let share = load_share(file)?;

            let expected = Amount {
                amount: amount.parse()?,
                unit: CurrencyUnit::new(unit).expect("valid currency unit"),
            };

            validate(&client, &share, expected).await?;
        }
        [base, command, file] if command == "history" => {
            let client = EbillClient::new(Url::parse(base)?);

            let share = load_share(file)?;

            history(&client, &share).await?;
        }
        [base, command, file] if command == "negative" => {
            let share = load_share(file)?;

            negative_tests(&Url::parse(base)?, &share).await?;
        }
        _ => {
            eprintln!(
                "Usage:
  shared_bill_client BASE_URL identity
  shared_bill_client BASE_URL validate FILE AMOUNT UNIT
  shared_bill_client BASE_URL history FILE
  shared_bill_client BASE_URL negative FILE

AMOUNT is expressed in minor units.
Example: 10000 usd represents 100 USD."
            );
            std::process::exit(2);
        }
    }
    Ok(())
}

fn load_share(path: impl AsRef<Path>) -> Result<SharedBill> {
    let bytes = std::fs::read(path)?;
    Ok(serde_json::from_slice(&bytes)?)
}

async fn validate(client: &EbillClient, share: &SharedBill, expected: Amount) -> Result<()> {
    let info = client.validate_and_decrypt_shared_bill(share).await?;
    assert_eq!(info.id, share.bill_id, "Returned bill ID differs",);
    assert_eq!(info.sum, expected, "Incorrect nominal bill amount",);
    assert_eq!(info.file_urls, share.file_urls, "Returned file URLs differ",);
    println!("{}", serde_json::to_string_pretty(&info)?,);
    println!("PASS: shared bill validation ({})", share.bill_id,);
    Ok(())
}

async fn history(client: &EbillClient, share: &SharedBill) -> Result<()> {
    let history = client
        .get_shared_bill_history(share.bill_id.clone(), share.data.clone())
        .await?;
    assert!(!history.is_empty(), "Empty bill history");
    println!("{}", serde_json::to_string_pretty(&history)?,);
    println!("PASS: shared bill history ({} blocks)", history.len(),);
    Ok(())
}

async fn expect_rejected<T: Serialize>(
    client: &reqwest::Client,
    base: &Url,
    endpoint: &str,
    payload: &T,
    description: &str,
) -> Result<()> {
    let response = client
        .post(base.join(endpoint)?)
        .json(payload)
        .send()
        .await?;

    let status = response.status();
    let body = response.text().await?;
    assert!(
        status.is_client_error(),
        "{description}: expected 4xx, got {status}: {body}",
    );
    println!("PASS: {description} ({status})");
    Ok(())
}

async fn negative_tests(base: &Url, share: &SharedBill) -> Result<()> {
    let client = reqwest::Client::new();
    let validation_ep = EbillClient::VALIDATE_AND_DECRYPT_SHARED_BILL_EP_V1;
    let history_ep = EbillClient::GET_SHARED_BILL_HISTORY_EP_V1;
    let prefix_ep = EbillClient::VALIDATE_ENDORSED_BILL_MATCHES_SHARED_BILL_EP_V1;

    let control = client
        .post(base.join(validation_ep)?)
        .json(share)
        .send()
        .await?
        .error_for_status()?;
    let _: bcr_common::wire::quotes::BillInfo = control.json().await?;

    // Incorrect outer shared-data hash
    let mut invalid_hash = share.clone();
    invalid_hash.hash = "00".repeat(32);

    expect_rejected(
        &client,
        base,
        validation_ep,
        &invalid_hash,
        "Invalid shared hash",
    )
    .await?;

    // Incorrect holder signature
    let mut invalid_signature = share.clone();
    invalid_signature.signature = "00".repeat(64);

    expect_rejected(
        &client,
        base,
        validation_ep,
        &invalid_signature,
        "Invalid holder signature",
    )
    .await?;

    // Invalid base58 ciphertext
    let mut invalid_data = share.clone();
    invalid_data.data = "0OIl".to_owned();

    expect_rejected(
        &client,
        base,
        validation_ep,
        &invalid_data,
        "Invalid encrypted share",
    )
    .await?;

    let invalid_shared_data = SharedBillData {
        bill_id: share.bill_id.clone(),
        data: invalid_data.data,
    };

    expect_rejected(
        &client,
        base,
        history_ep,
        &invalid_shared_data,
        "Invalid encrypted history",
    )
    .await?;

    expect_rejected(
        &client,
        base,
        prefix_ep,
        &invalid_shared_data,
        "Invalid encrypted prefix",
    )
    .await?;
    println!("PASS: all negative HTTP checks");
    Ok(())
}
