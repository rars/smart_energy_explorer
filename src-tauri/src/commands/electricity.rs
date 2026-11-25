use std::collections::BTreeMap;

use chrono::{Datelike, NaiveDate, NaiveDateTime, Timelike};
use chrono_tz::Europe::London;
use log::{debug, warn};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use tauri::{async_runtime, State};

use super::tariff::{DailyCost, StandingCharge, TariffHistoryResponse, UnitPrice};
use super::ApiError;
use crate::data::consumption::ElectricityConsumptionRecord;
use crate::{
    data::{
        consumption::{ConsumptionRepository, SqliteElectricityConsumptionRepository},
        tariff::{SqliteElectricityTariffRepository, TariffRepository},
    },
    utils::parse_iso_string_to_naive_date,
    AppState,
};

#[derive(Serialize, PartialEq, Debug)]
pub struct ElectricityConsumption {
    #[serde(serialize_with = "crate::serde_utils::serialize_naive_as_utc")]
    pub timestamp: NaiveDateTime,
    pub value: i64,
}

#[derive(Serialize, Debug)]
pub struct DailyElectricityConsumption {
    pub timestamp: NaiveDate,
    pub value: i64,
}

#[derive(Serialize, Debug)]
pub struct MonthlyElectricityConsumption {
    pub timestamp: NaiveDate,
    pub value: i64,
}

/// A time-of-use unit-price window. Times are minutes after midnight in
/// Europe/London time. `day_of_week` uses 0 for Sunday through 6 for Saturday;
/// omitting it makes the window apply every day.
#[derive(Deserialize, Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct TimeOfUseRate {
    pub start_minutes: u16,
    pub end_minutes: u16,
    pub unit_price_pence: Decimal,
    pub day_of_week: Option<u8>,
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ElectricityTariffEstimateRequest {
    pub standing_charge_pence: Decimal,
    pub default_unit_price_pence: Decimal,
    pub rates: Vec<TimeOfUseRate>,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct CostAtRate {
    pub rate: Option<TimeOfUseRate>,
    pub unit_price_pence: Decimal,
    pub energy_consumed_kwh: Decimal,
    pub energy_cost_pence: Decimal,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ElectricityTariffEstimate {
    pub total_consumption_kwh: Decimal,
    pub total_consumption_cost_pence: Decimal,
    pub total_standing_charge_cost_pence: Decimal,
    pub average_unit_price_pence: Decimal,
    pub cost_breakdown: Vec<CostAtRate>,
}

fn is_valid_rate(rate: &TimeOfUseRate) -> bool {
    !(rate.start_minutes >= 24 * 60
        || rate.end_minutes >= 24 * 60
        || rate.start_minutes == rate.end_minutes
        || rate.unit_price_pence < Decimal::ZERO
        || rate.day_of_week.is_some_and(|day| day > 6))
}

fn validate_tariff(tariff: &ElectricityTariffEstimateRequest) -> Result<(), ApiError> {
    if tariff.default_unit_price_pence < Decimal::ZERO {
        return Err(ApiError::Custom(
            "The fallback unit price must be a non-negative number".into(),
        ));
    }

    for rate in &tariff.rates {
        if !is_valid_rate(rate) {
            return Err(ApiError::Custom(
                "Each tariff window needs valid times, a non-negative price, and a valid day"
                    .into(),
            ));
        }
    }

    Ok(())
}

fn rate_applies(rate: &TimeOfUseRate, timestamp: NaiveDateTime) -> bool {
    let local_time = timestamp.and_utc().with_timezone(&London);
    let minute = (local_time.hour() * 60 + local_time.minute()) as u16;
    let day_matches = rate
        .day_of_week
        .is_none_or(|day| day == local_time.weekday().num_days_from_sunday() as u8);
    let time_matches = if rate.start_minutes < rate.end_minutes {
        minute >= rate.start_minutes && minute < rate.end_minutes
    } else {
        // A window such as 22:00–06:00 spans midnight.
        minute >= rate.start_minutes || minute < rate.end_minutes
    };

    day_matches && time_matches
}

fn price_for_timestamp(
    tariff: &ElectricityTariffEstimateRequest,
    timestamp: NaiveDateTime,
) -> Decimal {
    // Day-specific rates intentionally win over everyday rates. Within each
    // group, the first matching row wins, making overlaps predictable.
    tariff
        .rates
        .iter()
        .find(|rate| rate.day_of_week.is_some() && rate_applies(rate, timestamp))
        .or_else(|| {
            tariff
                .rates
                .iter()
                .find(|rate| rate_applies(rate, timestamp))
        })
        .map(|rate| rate.unit_price_pence)
        .unwrap_or(tariff.default_unit_price_pence)
}

fn rate_index_for_timestamp(
    tariff: &ElectricityTariffEstimateRequest,
    timestamp: NaiveDateTime,
    energy_consumption_wh: i64,
) -> (Option<usize>, i64) {
    // Day-specific rates intentionally win over everyday rates. Within each
    // group, the first matching row wins, making overlaps predictable.
    tariff
        .rates
        .iter()
        .enumerate()
        .find(|&(_, rate)| rate.day_of_week.is_some() && rate_applies(rate, timestamp))
        .or_else(|| {
            tariff
                .rates
                .iter()
                .enumerate()
                .find(|&(_, rate)| rate_applies(rate, timestamp))
        })
        .map(|(idx, _)| (Some(idx), energy_consumption_wh))
        .unwrap_or((None, energy_consumption_wh))
}

fn estimate_standing_charge_cost_pence(
    start: &NaiveDate,
    end: &NaiveDate,
    standing_charge_pence: Decimal,
) -> Decimal {
    let num_days: Decimal = (*end - *start).num_days().into();
    num_days * standing_charge_pence
}

fn calculate_electricity_tariff_cost_estimate(
    tariff: ElectricityTariffEstimateRequest,
    consumption: Vec<ElectricityConsumptionRecord>,
    total_standing_charge_cost_pence: Decimal,
) -> Result<ElectricityTariffEstimate, ApiError> {
    let total_consumption_kwh = Decimal::from(
        consumption
            .iter()
            .map(|record| record.energy_consumption_wh)
            .sum::<i64>(),
    ) / Decimal::ONE_THOUSAND;

    let mut rs: Vec<_> = consumption
        .iter()
        .map(|record| {
            rate_index_for_timestamp(&tariff, record.timestamp, record.energy_consumption_wh)
        })
        .collect();

    rs.sort();

    let mut cost_breakdown: Vec<CostAtRate> = Vec::new();
    for item in rs.chunk_by(|a, b| a.0 == b.0) {
        let (rate, unit_price_pence) = if let Some((rate_index, _)) = item.first() {
            if let Some(rate) = rate_index.and_then(|idx| tariff.rates.get(idx)) {
                (Some(rate.clone()), rate.unit_price_pence)
            } else {
                (None, tariff.default_unit_price_pence)
            }
        } else {
            (None, Decimal::ZERO)
        };

        let energy_consumed_kwh: Decimal =
            Decimal::from(item.iter().map(|x| x.1).sum::<i64>()) / Decimal::ONE_THOUSAND;

        let energy_cost_pence = unit_price_pence * energy_consumed_kwh;

        cost_breakdown.push(CostAtRate {
            rate,
            unit_price_pence,
            energy_consumed_kwh,
            energy_cost_pence,
        });
    }

    let total_consumption_cost_pence: Decimal = consumption
        .iter()
        .map(|record| {
            (Decimal::from(record.energy_consumption_wh) / Decimal::ONE_THOUSAND)
                * price_for_timestamp(&tariff, record.timestamp)
        })
        .sum();

    Ok(ElectricityTariffEstimate {
        total_consumption_kwh,
        total_consumption_cost_pence,
        total_standing_charge_cost_pence,
        average_unit_price_pence: if total_consumption_kwh > Decimal::ZERO {
            total_consumption_cost_pence / total_consumption_kwh
        } else {
            Decimal::ZERO
        },
        cost_breakdown,
    })
}

#[tauri::command]
pub async fn estimate_electricity_tariff_cost(
    app_state: State<'_, AppState>,
    start_date: String,
    end_date: String,
    tariff: ElectricityTariffEstimateRequest,
) -> Result<ElectricityTariffEstimate, ApiError> {
    validate_tariff(&tariff)?;

    let start = parse_iso_string_to_naive_date(&start_date)?;
    let end = parse_iso_string_to_naive_date(&end_date)?;

    let total_standing_charge_cost_pence =
        estimate_standing_charge_cost_pence(&start, &end, tariff.standing_charge_pence);

    let connection_pool_clone = app_state.db_pool.clone();

    let consumption = async_runtime::spawn_blocking(move || {
        let repository = SqliteElectricityConsumptionRepository::new(connection_pool_clone);
        repository.get_raw(start, end)
    })
    .await
    .map_err(|e| ApiError::Custom(format!("Database query failed: {}", e)))?
    .map_err(ApiError::RepositoryError)?;

    calculate_electricity_tariff_cost_estimate(
        tariff,
        consumption,
        total_standing_charge_cost_pence,
    )
}

#[tauri::command]
pub async fn get_raw_electricity_consumption(
    app_state: State<'_, AppState>,
    start_date: String,
    end_date: String,
) -> Result<Vec<ElectricityConsumption>, ApiError> {
    debug!(
        "get_raw_electricity_consumption({}, {}) called",
        start_date, end_date
    );

    let start = parse_iso_string_to_naive_date(&start_date)?;
    let end = parse_iso_string_to_naive_date(&end_date)?;

    let connection_pool_clone = app_state.db_pool.clone();

    let result = async_runtime::spawn_blocking(move || {
        let repository = SqliteElectricityConsumptionRepository::new(connection_pool_clone);

        repository.get_raw(start, end)
    })
    .await;

    if let Ok(ans) = result {
        match ans {
            Ok(ans) => {
                return Ok(ans
                    .iter()
                    .map(|x| ElectricityConsumption {
                        timestamp: x.timestamp,
                        value: x.energy_consumption_wh,
                    })
                    .collect());
            }
            Err(_) => {
                return Err(ApiError::Custom("Database query failed".into()));
            }
        }
    } else {
        return Err(ApiError::Custom("Database query failed".into()));
    }
}

#[tauri::command]
pub async fn get_daily_electricity_consumption(
    app_state: State<'_, AppState>,
    start_date: String,
    end_date: String,
) -> Result<Vec<DailyElectricityConsumption>, ApiError> {
    debug!(
        "get_daily_electricity_consumption called({}, {})",
        start_date, end_date
    );

    let start = parse_iso_string_to_naive_date(&start_date)?;
    let end = parse_iso_string_to_naive_date(&end_date)?;

    let connection_pool_clone = app_state.db_pool.clone();

    let daily_consumption = async_runtime::spawn_blocking(move || {
        let repository = SqliteElectricityConsumptionRepository::new(connection_pool_clone);

        repository.get_daily(start, end)
    })
    .await
    .map_err(|e| ApiError::Custom(format!("Database query failed: {}", e)))?
    .map_err(ApiError::from)?;

    Ok(daily_consumption
        .iter()
        .map(|x| DailyElectricityConsumption {
            timestamp: x.0,
            value: x.1,
        })
        .collect())
}

#[tauri::command]
pub async fn get_monthly_electricity_consumption(
    app_state: State<'_, AppState>,
    start_date: String,
    end_date: String,
) -> Result<Vec<MonthlyElectricityConsumption>, ApiError> {
    debug!(
        "get_monthly_electricity_consumption({}, {}) called",
        start_date, end_date
    );

    let start = parse_iso_string_to_naive_date(&start_date)?;
    let end = parse_iso_string_to_naive_date(&end_date)?;

    let connection_pool_clone = app_state.db_pool.clone();

    let monthly_consumption = async_runtime::spawn_blocking(move || {
        let repository = SqliteElectricityConsumptionRepository::new(connection_pool_clone);

        repository.get_monthly(start, end)
    })
    .await
    .map_err(|e| ApiError::Custom(format!("Database query failed: {}", e)))?
    .map_err(ApiError::from)?;

    Ok(monthly_consumption
        .iter()
        .map(|x| MonthlyElectricityConsumption {
            timestamp: x.0,
            value: x.1,
        })
        .collect())
}

#[tauri::command]
pub async fn get_electricity_tariff_history(
    app_state: State<'_, AppState>,
) -> Result<TariffHistoryResponse, ApiError> {
    let connection_pool_clone = app_state.db_pool.clone();

    let standing_charge_history = async_runtime::spawn_blocking(move || {
        let repository = SqliteElectricityTariffRepository::new(connection_pool_clone);

        repository.get_standing_charge_history()
    })
    .await
    .map_err(|e| ApiError::Custom(format!("Error: {}", e)))?
    .map_err(ApiError::RepositoryError)?;

    let connection_pool_clone = app_state.db_pool.clone();

    let unit_price_history = async_runtime::spawn_blocking(move || {
        let repository = SqliteElectricityTariffRepository::new(connection_pool_clone);

        repository.get_unit_price_history()
    })
    .await
    .map_err(|e| ApiError::Custom(format!("Error: {}", e)))?
    .map_err(ApiError::RepositoryError)?;

    let standing_charges = standing_charge_history
        .iter()
        .map(|x| StandingCharge {
            start_date: x.start_date,
            standing_charge_pence: x.standing_charge_pence,
        })
        .collect::<Vec<_>>();

    let unit_prices = unit_price_history
        .iter()
        .map(|x| UnitPrice {
            price_effective_time: x.price_effective_time,
            unit_price_pence: x.unit_price_pence,
        })
        .collect::<Vec<_>>();

    Ok(TariffHistoryResponse {
        standing_charges,
        unit_prices,
    })
}

#[tauri::command]
pub async fn get_electricity_cost_history(
    app_state: State<'_, AppState>,
    start_date: String,
    end_date: String,
) -> Result<Vec<DailyCost>, ApiError> {
    debug!("get_electricity_cost_history called");

    let start = parse_iso_string_to_naive_date(&start_date)?;
    let end = parse_iso_string_to_naive_date(&end_date)?;

    let connection_pool_clone = app_state.db_pool.clone();

    let mut consumption = async_runtime::spawn_blocking(move || {
        let repository = SqliteElectricityConsumptionRepository::new(connection_pool_clone);

        repository.get_daily(start, end)
    })
    .await
    .map_err(|e| ApiError::Custom(format!("Error: {}", e)))?
    .map_err(ApiError::RepositoryError)?;

    consumption.sort_by_key(|x| x.0);

    let tariff_history = get_electricity_tariff_history(app_state.clone()).await?;

    let mut standing_charges_map: BTreeMap<NaiveDateTime, f64> = BTreeMap::new();

    for sc in tariff_history.standing_charges {
        standing_charges_map.insert(sc.start_date, sc.standing_charge_pence);
    }

    let mut unit_prices_map: BTreeMap<NaiveDateTime, f64> = BTreeMap::new();

    for up in tariff_history.unit_prices {
        unit_prices_map.insert(up.price_effective_time, up.unit_price_pence);
    }

    let mut daily_costs: Vec<DailyCost> = vec![];

    for c in consumption {
        let standing_charge = standing_charges_map
            .range(..=NaiveDateTime::from(c.0))
            .next_back()
            .map(|(_, v)| *v);

        let unit_price = unit_prices_map
            .range(..=NaiveDateTime::from(c.0))
            .next_back()
            .map(|(_, v)| *v);

        if let (Some(sc), Some(up)) = (standing_charge, unit_price) {
            daily_costs.push(DailyCost {
                date: c.0,
                cost_pence: sc + (((c.1 as f64) * up) / 1000.0),
            });
        } else {
            warn!(
                "Missing a value: standing charge = {:?}, unit price = {:?}",
                standing_charge, unit_price
            );
        }
    }

    Ok(daily_costs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use rust_decimal_macros::dec;

    fn ndt(year: i32, month: u32, day: u32, hour: u32, min: u32, sec: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(year, month, day)
            .unwrap()
            .and_hms_opt(hour, min, sec)
            .unwrap()
    }

    #[test]
    fn day_specific_window_overrides_everyday_window() {
        let tariff = ElectricityTariffEstimateRequest {
            standing_charge_pence: dec!(42.22),
            default_unit_price_pence: dec!(33.68),
            rates: vec![
                TimeOfUseRate {
                    start_minutes: 12 * 60,
                    end_minutes: 15 * 60,
                    unit_price_pence: dec!(15.0),
                    day_of_week: None,
                },
                TimeOfUseRate {
                    start_minutes: 12 * 60,
                    end_minutes: 14 * 60,
                    unit_price_pence: Decimal::ZERO,
                    day_of_week: Some(0),
                },
            ],
        };
        let sunday = London
            .with_ymd_and_hms(2026, 11, 22, 13, 0, 0)
            .single()
            .unwrap()
            .naive_utc();
        let monday = London
            .with_ymd_and_hms(2026, 11, 23, 13, 0, 0)
            .single()
            .unwrap()
            .naive_utc();

        assert_eq!(price_for_timestamp(&tariff, sunday), Decimal::ZERO);
        assert_eq!(price_for_timestamp(&tariff, monday), dec!(15.0));
    }

    #[test]
    fn rate_applies_returns_true_when_within_time_window() {
        let rate = TimeOfUseRate {
            start_minutes: 120,
            end_minutes: 240,
            unit_price_pence: dec!(1.23),
            day_of_week: None,
        };

        assert!(rate_applies(&rate, ndt(2026, 12, 1, 2, 0, 0)));
        assert!(rate_applies(&rate, ndt(2026, 12, 1, 3, 0, 0)));
        assert!(rate_applies(&rate, ndt(2026, 12, 1, 3, 59, 59)));
    }

    #[test]
    fn rate_applies_returns_false_when_outside_time_window() {
        let rate = TimeOfUseRate {
            start_minutes: 120,
            end_minutes: 240,
            unit_price_pence: dec!(1.23),
            day_of_week: None,
        };

        assert_eq!(rate_applies(&rate, ndt(2026, 12, 1, 1, 59, 59)), false);
        assert_eq!(rate_applies(&rate, ndt(2026, 12, 1, 4, 0, 0)), false);
    }

    #[test]
    fn rate_applies_returns_true_when_within_time_window_spanning_midnight() {
        let rate = TimeOfUseRate {
            start_minutes: 1380,
            end_minutes: 120,
            unit_price_pence: dec!(1.23),
            day_of_week: None,
        };

        assert!(rate_applies(&rate, ndt(2026, 11, 30, 23, 0, 0)));
        assert!(rate_applies(&rate, ndt(2026, 12, 1, 0, 0, 0)));
        assert!(rate_applies(&rate, ndt(2026, 12, 1, 1, 59, 59)));
    }

    #[test]
    fn rate_applies_returns_false_when_outside_time_window_spanning_midnight() {
        let rate = TimeOfUseRate {
            start_minutes: 1380,
            end_minutes: 120,
            unit_price_pence: dec!(1.23),
            day_of_week: None,
        };

        assert_eq!(rate_applies(&rate, ndt(2026, 11, 30, 22, 59, 59)), false);
        assert_eq!(rate_applies(&rate, ndt(2026, 12, 1, 2, 0, 0)), false);
    }

    #[test]
    fn validate_tariff_rejects_equal_start_and_end_minutes() {
        let request = ElectricityTariffEstimateRequest {
            standing_charge_pence: Default::default(),
            default_unit_price_pence: Default::default(),
            rates: vec![TimeOfUseRate {
                start_minutes: 0,
                end_minutes: 0,
                unit_price_pence: Default::default(),
                day_of_week: None,
            }],
        };

        assert!(validate_tariff(&request).is_err());
    }

    #[test]
    fn validate_tariff_rejects_day_of_week_greater_than_six() {
        let request = ElectricityTariffEstimateRequest {
            standing_charge_pence: Default::default(),
            default_unit_price_pence: Default::default(),
            rates: vec![TimeOfUseRate {
                start_minutes: 0,
                end_minutes: 60,
                unit_price_pence: Default::default(),
                day_of_week: Some(7),
            }],
        };

        assert!(validate_tariff(&request).is_err());
    }

    #[test]
    fn validate_tariff_rejects_negative_unit_price() {
        let request = ElectricityTariffEstimateRequest {
            standing_charge_pence: Default::default(),
            default_unit_price_pence: dec!(-0.01),
            rates: vec![TimeOfUseRate {
                start_minutes: 0,
                end_minutes: 60,
                unit_price_pence: Default::default(),
                day_of_week: Some(6),
            }],
        };

        assert!(validate_tariff(&request).is_err());
    }

    #[test]
    fn validate_tariff_accepts_valid_request() {
        let request = ElectricityTariffEstimateRequest {
            standing_charge_pence: dec!(0.01),
            default_unit_price_pence: dec!(0.01),
            rates: vec![TimeOfUseRate {
                start_minutes: 0,
                end_minutes: 60,
                unit_price_pence: Decimal::ZERO,
                day_of_week: Some(6),
            }],
        };

        assert!(validate_tariff(&request).is_ok());
    }

    #[test]
    fn estimate_standing_charge_cost_pence_should_calculate_n_day_cost() {
        let start = NaiveDate::from_ymd_opt(2026, 11, 30).unwrap();
        let end = NaiveDate::from_ymd_opt(2026, 12, 3).unwrap();

        assert_eq!(
            estimate_standing_charge_cost_pence(&start, &end, dec!(40.0)),
            dec!(120.0)
        );
        assert_eq!(
            estimate_standing_charge_cost_pence(&start, &start, dec!(40.0)),
            dec!(0.0)
        );
    }

    #[test]
    fn calculate_electricity_tariff_cost_estimate_should_calculate_cost_estimate() {
        let tariff = ElectricityTariffEstimateRequest {
            standing_charge_pence: dec!(40.0),
            default_unit_price_pence: dec!(33.0),
            rates: vec![
                TimeOfUseRate {
                    start_minutes: 120,
                    end_minutes: 150,
                    unit_price_pence: dec!(15.0),
                    day_of_week: None,
                }
            ],
        };

        let consumption = vec![
            ElectricityConsumptionRecord {
                electricity_consumption_id: 0,
                timestamp: ndt(2026, 12, 1, 2, 0, 0),
                energy_consumption_wh: 2000,
                london_date_id: Some(20261201),
            }
        ];


        let estimate = calculate_electricity_tariff_cost_estimate(tariff, consumption, dec!(40.0));

        assert!(estimate.is_ok());

        let estimate = estimate.unwrap();

        assert_eq!(estimate.total_consumption_kwh, dec!(2.0));
        assert_eq!(estimate.total_standing_charge_cost_pence, dec!(40.0));
        assert_eq!(estimate.average_unit_price_pence, dec!(15.0));
        assert_eq!(estimate.total_consumption_cost_pence, dec!(30.0));
        assert_eq!(estimate.cost_breakdown.first().unwrap().energy_cost_pence, dec!(30.0));
    }

    #[test]
    fn calculate_electricity_tariff_cost_estimate_should_handle_empty_consumption() {
        let tariff = ElectricityTariffEstimateRequest {
            standing_charge_pence: dec!(40.0),
            default_unit_price_pence: dec!(33.0),
            rates: vec![TimeOfUseRate {
                start_minutes: 120,
                end_minutes: 150,
                unit_price_pence: dec!(15.0),
                day_of_week: None,
            }],
        };

        let estimate = calculate_electricity_tariff_cost_estimate(tariff, vec![], dec!(40.0)).unwrap();

        assert_eq!(estimate.total_consumption_kwh, dec!(0.0));
        assert_eq!(estimate.total_standing_charge_cost_pence, dec!(40.0));
        assert_eq!(estimate.average_unit_price_pence, dec!(0.0));
        assert_eq!(estimate.total_consumption_cost_pence, dec!(0.0));
        assert!(estimate.cost_breakdown.is_empty());
    }

    #[test]
    fn calculate_electricity_tariff_cost_estimate_should_use_default_rate_outside_tou_window() {
        let tariff = ElectricityTariffEstimateRequest {
            standing_charge_pence: dec!(40.0),
            default_unit_price_pence: dec!(33.0),
            rates: vec![TimeOfUseRate {
                start_minutes: 120, // 02:00
                end_minutes: 150,   // 02:30
                unit_price_pence: dec!(15.0),
                day_of_week: None,
            }],
        };

        // 01:59 is minute 119 -> outside [120, 150)
        let consumption = vec![ElectricityConsumptionRecord {
            electricity_consumption_id: 1,
            timestamp: ndt(2026, 12, 1, 1, 59, 0),
            energy_consumption_wh: 1000, // 1.0 kWh
            london_date_id: Some(20261201),
        }];

        let estimate =
            calculate_electricity_tariff_cost_estimate(tariff, consumption, dec!(40.0)).unwrap();

        assert_eq!(estimate.total_consumption_kwh, dec!(1.0));
        assert_eq!(estimate.total_consumption_cost_pence, dec!(33.0));
        assert_eq!(estimate.average_unit_price_pence, dec!(33.0));
    }

    #[test]
    fn calculate_electricity_tariff_cost_estimate_should_treat_end_minutes_as_exclusive() {
        let tariff = ElectricityTariffEstimateRequest {
            standing_charge_pence: dec!(40.0),
            default_unit_price_pence: dec!(33.0),
            rates: vec![TimeOfUseRate {
                start_minutes: 120, // 02:00
                end_minutes: 150,   // 02:30
                unit_price_pence: dec!(15.0),
                day_of_week: None,
            }],
        };

        // 02:30 is minute 150 -> assumes half-open interval [start_minutes, end_minutes)
        let consumption = vec![ElectricityConsumptionRecord {
            electricity_consumption_id: 2,
            timestamp: ndt(2026, 12, 1, 2, 30, 0),
            energy_consumption_wh: 1000,
            london_date_id: Some(20261201),
        }];

        let estimate =
            calculate_electricity_tariff_cost_estimate(tariff, consumption, dec!(40.0)).unwrap();

        assert_eq!(estimate.total_consumption_cost_pence, dec!(33.0));
        assert_eq!(estimate.average_unit_price_pence, dec!(33.0));
    }

    #[test]
    fn calculate_electricity_tariff_cost_estimate_should_filter_rates_by_day_of_week() {
        // 2026-12-01 is a Tuesday
        let tariff = ElectricityTariffEstimateRequest {
            standing_charge_pence: dec!(40.0),
            default_unit_price_pence: dec!(33.0),
            rates: vec![
                TimeOfUseRate {
                    start_minutes: 120,
                    end_minutes: 150,
                    unit_price_pence: dec!(10.0),
                    day_of_week: Some(1), // Monday
                },
                TimeOfUseRate {
                    start_minutes: 120,
                    end_minutes: 150,
                    unit_price_pence: dec!(15.0),
                    day_of_week: Some(2), // Tuesday
                },
            ],
        };

        let consumption = vec![ElectricityConsumptionRecord {
            electricity_consumption_id: 3,
            timestamp: ndt(2026, 12, 1, 2, 0, 0), // 1st Dec 2026 is Tuesday
            energy_consumption_wh: 2000, // 2.0 kWh
            london_date_id: Some(20261201),
        }];

        let estimate =
            calculate_electricity_tariff_cost_estimate(tariff, consumption, dec!(40.0)).unwrap();

        assert_eq!(estimate.total_consumption_cost_pence, dec!(30.0));
        assert_eq!(estimate.average_unit_price_pence, dec!(15.0));
    }

    #[test]
    fn calculate_electricity_tariff_cost_estimate_should_compute_weighted_average_across_mixed_rates() {
        let tariff = ElectricityTariffEstimateRequest {
            standing_charge_pence: dec!(40.0),
            default_unit_price_pence: dec!(30.0),
            rates: vec![TimeOfUseRate {
                start_minutes: 120,
                end_minutes: 150,
                unit_price_pence: dec!(10.0),
                day_of_week: None,
            }],
        };

        // 1.0 kWh @ 10p = 10p, plus 3.0 kWh @ 30p = 90p -> total 4.0 kWh, cost 100p, weighted avg 25.0p/kWh
        let consumption = vec![
            ElectricityConsumptionRecord {
                electricity_consumption_id: 4,
                timestamp: ndt(2026, 12, 1, 2, 0, 0),
                energy_consumption_wh: 1000,
                london_date_id: Some(20261201),
            },
            ElectricityConsumptionRecord {
                electricity_consumption_id: 5,
                timestamp: ndt(2026, 12, 1, 6, 0, 0),
                energy_consumption_wh: 3000,
                london_date_id: Some(20261201),
            },
        ];

        let estimate =
            calculate_electricity_tariff_cost_estimate(tariff, consumption, dec!(40.0)).unwrap();

        assert_eq!(estimate.total_consumption_kwh, dec!(4.0));
        assert_eq!(estimate.total_consumption_cost_pence, dec!(100.0));
        assert_eq!(estimate.average_unit_price_pence, dec!(25.0));
    }

    #[test]
    fn calculate_electricity_tariff_cost_estimate_should_accumulate_standing_charge_across_multiple_days() {
        let tariff = ElectricityTariffEstimateRequest {
            standing_charge_pence: dec!(40.0),
            default_unit_price_pence: dec!(33.0),
            rates: vec![],
        };

        let consumption = vec![
            ElectricityConsumptionRecord {
                electricity_consumption_id: 6,
                timestamp: ndt(2026, 12, 1, 10, 0, 0),
                energy_consumption_wh: 1000,
                london_date_id: Some(20261201),
            },
            ElectricityConsumptionRecord {
                electricity_consumption_id: 7,
                timestamp: ndt(2026, 12, 2, 10, 0, 0),
                energy_consumption_wh: 1000,
                london_date_id: Some(20261202),
            },
        ];

        let estimate =
            calculate_electricity_tariff_cost_estimate(tariff, consumption, dec!(80.0)).unwrap();

        assert_eq!(estimate.total_consumption_kwh, dec!(2.0));
        assert_eq!(estimate.total_standing_charge_cost_pence, dec!(80.0));
        assert_eq!(estimate.total_consumption_cost_pence, dec!(66.0));
    }

    #[test]
    fn calculate_electricity_tariff_cost_estimate_should_handle_zero_wh_record() {
        let tariff = ElectricityTariffEstimateRequest {
            standing_charge_pence: dec!(40.0),
            default_unit_price_pence: dec!(33.0),
            rates: vec![],
        };

        let consumption = vec![ElectricityConsumptionRecord {
            electricity_consumption_id: 8,
            timestamp: ndt(2026, 12, 1, 12, 0, 0),
            energy_consumption_wh: 0,
            london_date_id: Some(20261201),
        }];

        let estimate =
            calculate_electricity_tariff_cost_estimate(tariff, consumption, dec!(40.0)).unwrap();

        assert_eq!(estimate.total_consumption_kwh, dec!(0.0));
        assert_eq!(estimate.total_consumption_cost_pence, dec!(0.0));
        assert_eq!(estimate.average_unit_price_pence, dec!(0.0));
    }
}
