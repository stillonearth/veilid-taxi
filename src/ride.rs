use anyhow::*;
use serde::{Deserialize, Serialize};
use veilid_core::{RoutingContext, Target};

use crate::app::P2PTaxiMessage;

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct RideInfo {
    pub request_key: String,
    pub pedestrian_route: Vec<u8>,
    pub driver_route: Vec<u8>,
    pub cell: u64,
    pub price: u32,
    // pub ride_escrow: RideEscrow,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct RideEscrow {
    pub contract_id: String,
    pub token_contract_id: String,
    pub passenger_wallet: String,
    pub driver_wallet: String,
    pub amount_stroops: String,
    pub tx_hash: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum RideEscrowStatus {
    Funded,
    Cancelled,
    Released,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct RideInfoUpdate {
    pub ride_info: RideInfo,
    pub escrow_status: Option<RideEscrowStatus>,
    pub message: Option<String>,
}

pub async fn update_ride(
    rc: &RoutingContext,
    route_blob: Vec<u8>,
    ride_info: RideInfo,
    escrow_status: Option<RideEscrowStatus>,
    message: Option<String>,
) -> Result<()> {
    let api = rc.api();
    let route_id = api.import_remote_private_route(route_blob)?;

    let ride_info_update = RideInfoUpdate {
        ride_info,
        escrow_status,
        message,
    };

    let message = P2PTaxiMessage::RideInfoUpdate(ride_info_update.clone());
    let serialized_message = serde_json::to_vec(&message)?;

    rc.app_message(Target::RouteId(route_id), serialized_message)
        .await?;

    Ok(())
}
