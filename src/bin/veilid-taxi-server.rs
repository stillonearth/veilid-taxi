#[allow(recursion_depth_exceeding_limit)]
use std::{collections::HashMap, env::home_dir, net::SocketAddr, sync::Arc, time::Duration};

use axum::{
    extract::{
        ws::{WebSocket, WebSocketUpgrade},
        ConnectInfo,
    },
    response::IntoResponse,
    routing::any,
    Router,
};
use axum::{
    extract::{Query, State},
    http::StatusCode,
    routing::{get, post},
    Json,
};

use clap::Parser;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use tower_http::timeout::TimeoutLayer;
use veilid_core::RoutingContext;

use ztaxi::{
    app::{P2PApp, P2PAppState},
    driver::{accept_pedestrian_ride_request, find_requests},
    pedestrian::{publish_request, PedestianRideRequest},
    ride::{update_ride, RideEscrow, RideEscrowStatus, RideInfo},
    veilid::app_config,
};

#[derive(Parser, Debug)]
struct Args {
    #[arg(long, default_value = "127.0.0.1:3000")]
    listen: String,
}

const DEFAULT_MAX_PRICE_CENTS: u32 = 100;

#[derive(Deserialize)]
struct CreateRideRequest {
    latitude: f64,
    longitude: f64,
    max_price_cents: Option<u32>,
}

#[derive(Serialize)]
struct CreatedRideRequest {
    request_key: String,
    route_id: String,
    board_key: String,
    slot: u16,
}

#[derive(Deserialize)]
struct AcceptRideRequest {
    request_key: String,
    message: String,
    driver_wallet: String,
}

#[derive(Serialize)]
struct AcceptedRideRequest {
    request_key: String,
    driver_route: Vec<u8>,
    pedestrian_route: Vec<u8>,
    driver_wallet: String,
}

#[derive(Deserialize)]
struct UpdateRideRequest {
    request_key: String,
    message: Option<String>,
    escrow_status: Option<RideEscrowStatus>,
    ride_escrow: Option<RideEscrow>,
}

#[derive(Deserialize)]
struct Location {
    latitude: f64,
    longitude: f64,
}

type PedestrianRequests = HashMap<String, PedestianRideRequest>;

#[derive(Clone)]
struct WebAppState {
    rc: RoutingContext,
    pr: Arc<Mutex<PedestrianRequests>>,
    p2p_app_state: P2PAppState,
}

type ApiError = (StatusCode, String);

fn internal(e: anyhow::Error) -> ApiError {
    (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

/// POST /requests: publish a ride request as a pedestrian
async fn create_request(
    State(state): State<WebAppState>,
    Json(body): Json<CreateRideRequest>,
) -> Result<Json<CreatedRideRequest>, ApiError> {
    let published = publish_request(
        &state.rc,
        body.latitude,
        body.longitude,
        body.max_price_cents.unwrap_or(DEFAULT_MAX_PRICE_CENTS),
    )
    .await
    .map_err(internal)?;

    Ok(Json(CreatedRideRequest {
        request_key: published.request_key.to_string(),
        route_id: published.route_id.to_string(),
        board_key: published.board_key.to_string(),
        slot: published.slot,
    }))
}

/// POST /requests/accept: accept a ride request as a driver and message the pedestrian
async fn accept_ride_request(
    State(state): State<WebAppState>,
    Json(body): Json<AcceptRideRequest>,
) -> Result<Json<AcceptedRideRequest>, ApiError> {
    let pr = state.pr.lock().await;

    let pedestrian_ride_request = pr
        .get(&body.request_key)
        .ok_or((StatusCode::NOT_FOUND, "unknown request_key".to_string()))?;

    let driver_ride_request = accept_pedestrian_ride_request(
        &state.rc,
        pedestrian_ride_request.route_blob.clone(),
        pedestrian_ride_request.clone(),
        body.message,
        body.driver_wallet,
    )
    .await
    .map_err(internal)?;

    Ok(Json(AcceptedRideRequest {
        request_key: pedestrian_ride_request.request_key.clone(),
        pedestrian_route: pedestrian_ride_request.route_blob.clone(),
        driver_route: driver_ride_request.driver_route.clone(),
        driver_wallet: driver_ride_request.driver_wallet.clone(),
    }))
}

/// POST /requests/update: update ride status: escrow or send message
async fn update_ride_info(
    State(state): State<WebAppState>,
    Json(body): Json<UpdateRideRequest>,
) -> Result<Json<RideInfo>, ApiError> {
    let pr = state.pr.lock().await;
    let pedesrtian_ride_request = pr
        .get(&body.request_key)
        .ok_or((StatusCode::NOT_FOUND, "unknown request_key".to_string()))?;

    let ride_info = RideInfo {
        request_key: pedesrtian_ride_request.request_key.clone(),
        cell: pedesrtian_ride_request.cell,
        price: pedesrtian_ride_request.max_price_cents,
        ride_escrow: body.ride_escrow,
    };

    update_ride(
        &state.rc,
        pedesrtian_ride_request.route_blob.clone(),
        ride_info.clone(),
        body.escrow_status,
        body.message,
    )
    .await
    .map_err(internal)?;

    Ok(Json(ride_info.clone()))
}

/// GET /requests?latitude=..&longitude=..: list ride requests near a location
async fn list_requests(
    State(state): State<WebAppState>,
    Query(loc): Query<Location>,
) -> Result<Json<Vec<PedestianRideRequest>>, ApiError> {
    let requests = find_requests(&state.rc, loc.latitude, loc.longitude)
        .await
        .map_err(internal)?;

    let mut pr = state.pr.lock().await;
    for request in requests.iter() {
        pr.insert(request.request_key.clone(), request.clone());
    }

    Ok(Json(requests))
}

// ---------------
// WebSocket Logic
// ---------------

async fn ws_handler(
    State(state): State<WebAppState>,
    ws: WebSocketUpgrade,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_socket(socket, addr, state.p2p_app_state))
}

/// Actual websocket statemachine (one will be spawned per connection)
async fn handle_socket(mut socket: WebSocket, _who: SocketAddr, p2p_app_state: P2PAppState) {
    loop {
        tokio::select! {
            Ok(ride_request) = p2p_app_state.on_driver_ride_request.recv_async() => {

                let json = serde_json::to_string(&ride_request).unwrap();
                if socket
                    .send(axum::extract::ws::Message::Text(json.into()))
                    .await.is_err() {
                        break;
                    }
            }
            Ok(ride_response) = p2p_app_state.on_pedestrian_ride_response.recv_async() => {
                let json = serde_json::to_string(&ride_response).unwrap();

                if socket
                    .send(axum::extract::ws::Message::Text(json.into()))
                    .await.is_err() {
                        break;
                    }
            }

            Ok(ride_info) = p2p_app_state.on_ride_info_update.recv_async() => {
                let json = serde_json::to_string(&ride_info).unwrap();

                println!("json {}", json);

                if socket
                    .send(axum::extract::ws::Message::Text(json.into()))
                    .await.is_err() {
                        break;
                    }
            }
        }
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let config = app_config("veilid-taxi-server", Some(home_dir().unwrap()));

    let mut app = P2PApp::new(config).await?;
    let app_state = app.app_state.clone();

    let _ = app
        .start(|veilid_api| async move {
            let app_state = WebAppState {
                rc: veilid_api.clone().routing_context()?,
                pr: Arc::new(Mutex::new(PedestrianRequests::new())),
                p2p_app_state: app_state,
            };

            serve(app_state, &args.listen).await?;
            Ok(())
        })
        .await;

    Ok(())
}

async fn serve(state: WebAppState, addr: &str) -> anyhow::Result<()> {
    let default_timeout =
        TimeoutLayer::with_status_code(StatusCode::REQUEST_TIMEOUT, Duration::from_secs(180));

    let app = Router::new()
        .route("/requests", get(list_requests).post(create_request))
        .route("/requests/accept", post(accept_ride_request))
        .layer(default_timeout)
        .route("/ride/update", post(update_ride_info))
        .layer(default_timeout)
        .route("/ws", any(ws_handler))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind(addr).await?;
    println!("REST API listening on http://{addr}");
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async {
        let _ = tokio::signal::ctrl_c().await;
    })
    .await?;
    Ok(())
}
