#[path = "websocket.rs"]
mod websocket;

use anyhow::{Context, Result, ensure};
use bigdecimal::BigDecimal;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::OnceLock,
    time::Duration,
};
use trading_runtime::{
    adapters::live::*,
    application::{
        Broker, FatalBrokerError, Identity, SubmitOutcome,
        reconcile::{AccountSnapshot, OpenOrder},
        reports::{AccountValuation, StartupAssets, startup_component},
    },
    config::Config,
    domain::{
        BrokerAmount, Kind, MarketQuote, OrderIntent, OrderTerms, OrderUpdate, Quote, Side, Status,
    },
};

const BASE: &str = "https://openapi.tossinvest.com";

const STOCK_LIST: ApiOperation =
    ApiOperation::new("토스 GET", "stocks/all", "시장별 종목 목록 조회");
const OPEN_ORDERS: ApiOperation = ApiOperation::new("토스 GET", "orders", "주문 목록 조회");
const CONDITIONAL_ORDERS: ApiOperation =
    ApiOperation::new("토스 GET", "conditional-orders", "조건 주문 조회");
const HOLDINGS: ApiOperation = ApiOperation::new("토스 GET", "holdings", "보유 종목·잔고 조회");
const STOCKS: ApiOperation = ApiOperation::new("토스 GET", "stocks", "종목 정보 조회");
const CALENDAR: ApiOperation =
    ApiOperation::new("토스 GET", "market-calendar/KR", "국내 증시 거래일 조회");
const PRICE_LIMITS: ApiOperation = ApiOperation::new("토스 GET", "price-limits", "가격 제한 조회");
const BUYING_POWER: ApiOperation =
    ApiOperation::new("토스 GET", "buying-power", "매수 가능 금액 조회");
const COMMISSIONS: ApiOperation = ApiOperation::new("토스 GET", "commissions", "수수료 조회");
const SELLABLE: ApiOperation =
    ApiOperation::new("토스 GET", "sellable-quantity", "매도 가능 수량 조회");
const PRICES: ApiOperation = ApiOperation::new("토스 GET", "prices", "현재가 조회");
const ORDERBOOK: ApiOperation = ApiOperation::new("토스 GET", "orderbook", "호가 조회");
const ORDER_DETAIL: ApiOperation =
    ApiOperation::new("토스 GET", "orders/{id}", "개별 주문 체결 상태 조회");
const ACCOUNTS: ApiOperation =
    ApiOperation::new("토스 GET", "/api/v1/accounts", "증권 계좌 목록 조회");
const TOKEN: ApiOperation = ApiOperation::new("토스 POST", "/oauth2/token", "접근 토큰 발급");
const PLACE_ORDER: ApiOperation = ApiOperation::new("토스 POST", "orders", "주문 접수");
const CANCEL_ORDER: ApiOperation =
    ApiOperation::new("토스 POST", "orders/{id}/cancel", "주문 취소");

fn domestic_stock_value(holdings: &Value) -> Result<BigDecimal> {
    let amount = &holdings["marketValue"]["amount"];
    if amount.is_object() && amount["krw"].is_null() {
        ensure!(
            rows(holdings, "items")?
                .iter()
                .all(|item| item["currency"] == "USD"),
            "국내 보유 종목의 원화 평가액을 확인할 수 없습니다"
        );
        return Ok(0.into());
    }
    let equity = decimal(amount, "krw")?;
    ensure!(equity >= 0, "invalid Toss domestic stock valuation");
    Ok(equity)
}

#[derive(Deserialize)]
struct Credentials {
    client_id: String,
    client_secret: String,
}

pub struct Toss {
    base: String,
    http: Http,
    stock_list_http: Http,
    credentials: Credentials,
    account: AccountPin,
    seq: OnceLock<i64>,
    token: TokenCache,
    shared_tokens: Option<sqlx::PgPool>,
    names: DailyStockNames,
}
pub async fn connect(cfg: &Config) -> Result<Toss> {
    Ok(Toss {
        base: BASE.into(),
        http: Http::new(Duration::from_millis(220))?,
        stock_list_http: Http::new(Duration::from_secs(1))?,
        credentials: serde_json::from_str(&cfg.credentials)
            .map_err(|_| anyhow::anyhow!("invalid Toss credentials JSON"))?,
        account: AccountPin::load(cfg).await?,
        seq: OnceLock::new(),
        token: TokenCache::default(),
        shared_tokens: Some(
            sqlx::postgres::PgPoolOptions::new()
                .max_connections(2)
                .connect_lazy_with(cfg.storage.connection_options()?),
        ),
        names: DailyStockNames::default(),
    })
}

impl Toss {
    async fn read_snapshots(
        &self,
        tracked: &BTreeSet<String>,
        filter: Option<&str>,
        automatic_exit: bool,
    ) -> Result<BTreeMap<String, AccountSnapshot>> {
        let observed_at = Utc::now();
        let params: Vec<_> = filter
            .map(|symbol| ("symbol", symbol))
            .into_iter()
            .collect();
        let assets = self.get(HOLDINGS, &params).await.context("잔고 조회")?;
        let key = self.account.key()?;
        let empty = |symbol: &str| AccountSnapshot {
            canonical_account: key.to_owned(),
            symbol: symbol.into(),
            observed_at,
            holding: 0.into(),
            acquisition_cost: Some(0.into()),
            available: None,
            open_orders: Vec::new(),
        };
        let mut snapshots = BTreeMap::new();
        for symbol in tracked {
            domestic(symbol)?;
            snapshots.insert(symbol.clone(), empty(symbol));
        }
        for row in rows(&assets, "items")? {
            if filter.is_none() && string(row, "currency")? == "USD" {
                continue;
            }
            let symbol = string(row, "symbol")?;
            ensure!(
                row["currency"] == "KRW" && filter.is_none_or(|s| s == symbol),
                "unexpected Toss holding"
            );
            let qty = decimal(row, "quantity")?;
            ensure!(qty >= 0, "invalid holding");
            if qty == 0 && !tracked.contains(symbol) {
                continue;
            }
            domestic(symbol)?;
            let entry = snapshots
                .entry(symbol.to_owned())
                .or_insert_with(|| empty(symbol));
            add_lot_cost(
                &mut entry.acquisition_cost,
                &qty,
                row,
                "averagePurchasePrice",
            );
            entry.holding += qty;
        }
        if snapshots.is_empty() {
            return Ok(snapshots);
        }
        // Only a single held position is eligible for an automatic exit.
        let mut held = snapshots.values().filter(|s| s.holding > 0);
        let sole = held
            .next()
            .filter(|_| held.next().is_none())
            .map(|s| s.symbol.clone());
        if let Some(symbol) = filter.or(sole.as_deref().filter(|_| automatic_exit)) {
            let value = self
                .get(SELLABLE, &[("symbol", symbol)])
                .await
                .context("매도 가능 수량 조회")?;
            snapshots
                .get_mut(symbol)
                .expect("requested snapshot")
                .available = Some(decimal(&value, "sellableQuantity")?);
        }
        let mut query = vec![("status", "OPEN")];
        query.extend(params);
        let page = self
            .get(OPEN_ORDERS, &query)
            .await
            .context("미체결 주문 조회")?;
        ensure!(page["hasNext"] == false, "incomplete Toss open orders");
        for o in rows(&page, "orders")? {
            if filter.is_none() && string(o, "currency")? == "USD" {
                continue;
            }
            let symbol = string(o, "symbol")?;
            ensure!(
                o["currency"] == "KRW" && filter.is_none_or(|s| s == symbol),
                "unexpected Toss open order"
            );
            if let Some(snapshot) = snapshots.get_mut(symbol) {
                snapshot.open_orders.push(OpenOrder {
                    broker_order_id: string(o, "orderId")?.into(),
                    remaining: decimal(o, "quantity")?
                        - decimal(&o["execution"], "filledQuantity")?,
                });
            }
        }
        Ok(snapshots)
    }
    fn total_valuation(&self, stocks: &BigDecimal, cash: &BigDecimal) -> Result<AccountValuation> {
        Ok(AccountValuation {
            canonical_account: self.account.key()?.to_owned(),
            observed_at: Utc::now(),
            currency: "KRW".into(),
            equity: stocks + cash,
            source: "Toss holdings.marketValue.amount.krw + KRW buying-power.cashBuyingPower"
                .into(),
        })
    }

    async fn krw_stock_value(&self) -> Result<BigDecimal> {
        let holdings = self
            .get(HOLDINGS, &[])
            .await
            .context("토스 국내 주식평가액 조회")?;
        domestic_stock_value(&holdings)
    }

    async fn stock_names(&self) -> Result<SymbolNames> {
        let mut names = SymbolNames::default();
        for market in ["KOSPI", "KOSDAQ", "KR_ETC"] {
            let list = self.get(STOCK_LIST, &[("market", market)]).await?;
            for stock in list.as_array().context("missing Toss stock list")? {
                let symbol = string(stock, "symbol")?;
                if domestic(symbol).is_ok() {
                    names.insert(string(stock, "name")?, symbol);
                }
            }
        }
        Ok(names)
    }

    async fn issue_token(&self) -> Result<Token> {
        let form = [
            ("grant_type", "client_credentials"),
            ("client_id", &self.credentials.client_id),
            ("client_secret", &self.credentials.client_secret),
        ];
        let token = success(
            self.http
                .send(
                    TOKEN,
                    self.http
                        .client
                        .post(format!("{}/oauth2/token", self.base))
                        .form(&form),
                )
                .await?,
        )
        .await?;
        let bearer = string(&token, "access_token")?.to_owned();
        let seconds = token["expires_in"]
            .as_i64()
            .context("missing token lifetime")?;
        ensure!((1..=604800).contains(&seconds), "invalid token lifetime");
        Ok(Token {
            bearer,
            expires: Utc::now() + chrono::Duration::seconds(seconds),
        })
    }

    async fn shared_token(&self) -> Result<Token> {
        let Some(pool) = &self.shared_tokens else {
            return self.issue_token().await;
        };
        let key = account_key(&self.credentials.client_id);
        let mut tx = pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("toss:oauth:{key}"))
            .execute(&mut *tx)
            .await?;
        let cached: Option<(String, DateTime<Utc>)> = sqlx::query_as(
            "SELECT bearer, expires_at FROM toss_auth.oauth_tokens WHERE client_key=$1
             AND expires_at > clock_timestamp() + interval '30 seconds'",
        )
        .bind(&key)
        .fetch_optional(&mut *tx)
        .await?;
        let token = if let Some((bearer, expires)) = cached {
            Token { bearer, expires }
        } else {
            let token = self.issue_token().await?;
            sqlx::query("INSERT INTO toss_auth.oauth_tokens VALUES ($1,$2,$3)
                ON CONFLICT (client_key) DO UPDATE SET bearer=excluded.bearer,expires_at=excluded.expires_at")
                .bind(&key).bind(&token.bearer).bind(token.expires).execute(&mut *tx).await?;
            token
        };
        tx.commit().await?;
        Ok(token)
    }

    async fn forget_shared(&self, bearer: &str) -> Result<()> {
        if let Some(pool) = &self.shared_tokens {
            sqlx::query("DELETE FROM toss_auth.oauth_tokens WHERE client_key=$1 AND bearer=$2")
                .bind(account_key(&self.credentials.client_id))
                .bind(bearer)
                .execute(pool)
                .await?;
        }
        Ok(())
    }

    async fn invalidate(&self, bearer: &str) -> Result<()> {
        self.forget_shared(bearer).await?;
        self.token.invalidate(bearer).await;
        Ok(())
    }

    async fn accounts(&self, token: &Token) -> Result<ApiResponse> {
        self.http
            .send(
                ACCOUNTS,
                self.http
                    .client
                    .get(format!("{}/api/v1/accounts", self.base))
                    .bearer_auth(&token.bearer),
            )
            .await
    }

    async fn verified_token(&self) -> Result<Token> {
        let mut token = self.shared_token().await?;
        let mut response = self.accounts(&token).await?;
        if response.raw.status() == reqwest::StatusCode::UNAUTHORIZED {
            self.forget_shared(&token.bearer).await?;
            token = self.shared_token().await?;
            response = self.accounts(&token).await?;
        }
        let accounts = success(response).await?;
        let mut matches = rows(&accounts, "result")?.iter().filter(|account| {
            account["accountType"] == "BROKERAGE"
                && self.account.selected().is_none_or(|key| {
                    account["accountNo"]
                        .as_str()
                        .is_some_and(|number| account_key(number) == key)
                })
        });
        let account = matches.next().ok_or(FatalBrokerError::AccountMismatch)?;
        ensure!(
            matches.next().is_none(),
            "multiple Toss brokerage accounts: set broker.account_key to the SHA-256 of the chosen accountNo"
        );
        let number = string(account, "accountNo")?;
        let seq = account["accountSeq"]
            .as_i64()
            .context("missing Toss account sequence")?;
        self.account.verify(number)?;
        ensure!(
            *self.seq.get_or_init(|| seq) == seq,
            FatalBrokerError::AccountMismatch
        );
        Ok(token)
    }

    async fn bearer(&self) -> Result<String> {
        self.token.get(async || self.verified_token().await).await
    }

    async fn get(&self, operation: ApiOperation, query: &[(&str, &str)]) -> Result<Value> {
        self.get_path(operation, operation.id, query).await
    }

    async fn get_path(
        &self,
        operation: ApiOperation,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<Value> {
        let http = if path == STOCK_LIST.id {
            &self.stock_list_http
        } else {
            &self.http
        };
        let mut retried = false;
        loop {
            let bearer = self.bearer().await?;
            let req = http
                .client
                .get(format!("{}/api/v1/{path}", self.base))
                .bearer_auth(&bearer)
                .header(
                    "X-Tossinvest-Account",
                    *self.seq.get().context("account not authenticated")?,
                )
                .query(query);
            let response = http.send(operation, req).await?;
            if response.raw.status() == reqwest::StatusCode::UNAUTHORIZED && !retried {
                self.invalidate(&bearer).await?;
                retried = true;
                continue;
            }
            let mut v = success(response).await?;
            ensure!(
                !v["result"].is_null(),
                "{operation} · 응답에서 result 필드를 찾을 수 없음"
            );
            return Ok(v["result"].take());
        }
    }
}
fn order_id(id: &str) -> Result<()> {
    ensure!(
        !id.is_empty()
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)),
        "invalid Toss order ID"
    );
    Ok(())
}

impl Toss {
    async fn post(
        &self,
        operation: ApiOperation,
        path: &str,
        body: &Value,
    ) -> Result<Result<Value, String>> {
        let bearer = self.bearer().await?;
        let req = self
            .http
            .client
            .post(format!("{}/api/v1/{path}", self.base))
            .bearer_auth(&bearer)
            .header(
                "X-Tossinvest-Account",
                *self.seq.get().context("account not authenticated")?,
            )
            .json(body);
        let response = self.http.send(operation, req).await?;
        if response.raw.status() == reqwest::StatusCode::UNAUTHORIZED {
            let (body, error) = read_broker_error(response).await;
            if body["error"]["code"] == "token-revoked" {
                self.invalidate(&bearer).await?;
                return Ok(Err("token-revoked".into()));
            }
            return Err(error);
        }
        if matches!(response.raw.status().as_u16(), 400 | 409 | 422) {
            let (body, error) = read_broker_error(response).await;
            let Some(code) = body["error"]["code"].as_str() else {
                return Err(error);
            };
            ensure!(
                matches!(
                    code,
                    "account-header-required"
                        | "confirm-high-value-required"
                        | "invalid-request"
                        | "opposite-pending-order-exists"
                        | "account-restricted"
                        | "insufficient-buying-power"
                        | "investor-exchange-not-integrated"
                        | "market-not-supported-for-stock"
                        | "max-order-amount-exceeded"
                        | "order-hours-closed"
                        | "order-type-not-allowed"
                        | "prerequisite-required"
                        | "price-out-of-range"
                        | "stock-restricted"
                ),
                error.context("Toss order outcome is uncertain")
            );
            return Ok(Err(code.into()));
        }
        let mut result = success(response).await?;
        Ok(Ok(result["result"].take()))
    }
}
impl Broker for Toss {
    async fn stream(&self, feed: &trading_runtime::application::realtime::Realtime) -> Result<()> {
        websocket::run(self, feed).await
    }

    fn symbol_name(&self, symbol: &str) -> Option<String> {
        self.names.display_name(symbol)
    }

    async fn refresh_symbol_names(&self) -> Result<()> {
        self.names.refresh(|| self.stock_names()).await
    }

    async fn resolve_symbol(&self, input: &str) -> Result<String> {
        if domestic(input).is_ok() {
            return Ok(input.into());
        }
        self.names.resolve(input, || self.stock_names()).await
    }

    fn portfolio_buy_kind(&self) -> Option<Kind> {
        Some(Kind::Market)
    }
    async fn inventory(&self) -> Result<std::collections::BTreeMap<String, BigDecimal>> {
        let orders = self.get(OPEN_ORDERS, &[("status", "OPEN")]).await?;
        ensure!(orders["hasNext"] == false, "incomplete Toss open orders");
        for row in rows(&orders, "orders")? {
            ensure!(
                string(row, "currency")? == "USD",
                "해당 시장의 미체결 주문 또는 확인할 수 없는 통화가 있습니다"
            );
        }
        let mut cursor = None::<String>;
        let mut previous = std::collections::HashSet::new();
        loop {
            let mut params = vec![("status", "OPEN")];
            if let Some(value) = cursor.as_deref() {
                params.push(("cursor", value));
            }
            let page = self.get(CONDITIONAL_ORDERS, &params).await?;
            for row in rows(&page, "conditionalOrders")? {
                ensure!(
                    string(row, "market")? == "US",
                    "해당 시장의 조건주문 또는 확인할 수 없는 시장이 있습니다"
                );
            }
            if !page["hasNext"]
                .as_bool()
                .context("missing conditional order pagination")?
            {
                break;
            }
            let next = string(&page, "nextCursor")?.to_owned();
            ensure!(
                previous.insert(next.clone()),
                "repeated conditional order cursor"
            );
            cursor = Some(next);
        }
        self.held_positions().await
    }

    async fn held_positions(&self) -> Result<std::collections::BTreeMap<String, BigDecimal>> {
        let assets = self.get(HOLDINGS, &[]).await?;
        let mut held = std::collections::BTreeMap::new();
        for row in rows(&assets, "items")? {
            if string(row, "currency")? == "USD" {
                continue;
            }
            ensure!(row["currency"] == "KRW", "unknown holding currency");
            let qty = decimal(row, "quantity")?;
            ensure!(qty >= 0, "invalid holding");
            if qty == 0 {
                continue;
            }
            let symbol = string(row, "symbol")?;
            domestic(symbol)?;
            ensure!(
                held.insert(symbol.into(), qty).is_none(),
                "unsupported or duplicate holding"
            );
        }
        Ok(held)
    }
    async fn terms(&self, i: &OrderIntent, original: Option<&str>) -> Result<OrderTerms> {
        stock_market(i)?;
        ensure!(original.is_none(), "market orders cannot be amended");
        if i.side == Side::Buy {
            let stocks = self.get(STOCKS, &[("symbols", &i.symbol)]).await?;
            let [stock] = stocks
                .as_array()
                .context("missing Toss stock information")?
                .as_slice()
            else {
                anyhow::bail!("토스에서 해당 종목을 확인할 수 없습니다");
            };
            let domestic = &stock["koreanMarketDetail"];
            ensure!(
                stock["symbol"] == i.symbol
                    && stock["currency"] == "KRW"
                    && stock["status"] == "ACTIVE"
                    && (domestic["krxTradingSuspended"] == false
                        || (domestic["nxtSupported"] == true
                            && domestic["nxtTradingSuspended"] == false)),
                "거래 가능한 국내주식으로 확인되지 않았습니다"
            );
        }
        let day = self.get(CALENDAR, &[]).await?;
        let session = &day["today"]["integrated"]["regularMarket"];
        let now = Utc::now();
        let close = DateTime::parse_from_rfc3339(string(session, "endTime")?)?.to_utc();
        ensure!(
            DateTime::parse_from_rfc3339(string(session, "startTime")?)?.to_utc() <= now
                && now < close,
            "국내 정규장 시간이 아닙니다"
        );
        let params = [("symbol", i.symbol.as_str())];
        let (qty, cash) = if i.side == Side::Buy {
            let limits = self.get(PRICE_LIMITS, &params).await?;
            let cash = self.krw_cash_buying_power().await?;
            ensure!(limits["currency"] == "KRW", "unexpected currency");
            let upper = decimal(&limits, "upperLimitPrice")?;
            let commissions = self.get(COMMISSIONS, &[]).await?;
            let fee = commissions
                .as_array()
                .context("missing commissions")?
                .iter()
                .filter(|r| r["marketCountry"] == "KR")
                .map(|r| decimal(r, "commissionRate"))
                .collect::<Result<Vec<_>>>()?
                .into_iter()
                .max()
                .context("missing KR commission")?;
            ensure!(upper > 0 && fee >= 0, "invalid cash buying terms");
            let qty = (&cash / (upper * (BigDecimal::from(1) + fee))).with_scale(0);
            (qty, Some(cash))
        } else {
            (
                decimal(&self.get(SELLABLE, &params).await?, "sellableQuantity")?,
                None,
            )
        };
        let mut terms = stock_terms(
            self.account.key()?,
            i,
            self.market_quote(&i.symbol).await?,
            qty,
            cash,
        )?;
        terms.valid_until = terms.valid_until.min(close);
        Ok(terms)
    }
    async fn submit(&self, i: &OrderIntent) -> Result<SubmitOutcome> {
        if let Err(e) = stock_market(i) {
            return Ok(SubmitOutcome::Blocked(e.to_string()));
        }
        let body = serde_json::json!({"clientOrderId":i.client_order_id,"symbol":i.symbol,"side":i.side.as_str(),"orderType":"MARKET","quantity":i.quantity.normalized().to_plain_string()});
        if i.client_order_id.len() > 36
            || !i
                .client_order_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
        {
            return Ok(SubmitOutcome::Blocked(
                "invalid Toss client order ID".into(),
            ));
        }
        let result = match self.post(PLACE_ORDER, PLACE_ORDER.id, &body).await? {
            Ok(r) => r,
            Err(reason) => return Ok(SubmitOutcome::Rejected(reason)),
        };
        ensure!(
            result["clientOrderId"] == i.client_order_id,
            "unexpected Toss acknowledgement"
        );
        Ok(SubmitOutcome::Accepted(string(&result, "orderId")?.into()))
    }
    async fn fetch(&self, id: &str) -> Result<OrderUpdate> {
        order_id(id)?;
        let o = self
            .get_path(ORDER_DETAIL, &format!("orders/{id}"), &[])
            .await?;
        ensure!(
            o["orderId"] == id && o["currency"] == "KRW" && o["orderType"] == "MARKET",
            "unexpected Toss order"
        );
        let qty = decimal(&o, "quantity")?;
        let ex = &o["execution"];
        let filled = decimal(ex, "filledQuantity")?;
        let left = &qty - &filled;
        let status = match string(&o, "status")? {
            "PENDING" | "PENDING_CANCEL" | "PARTIAL_FILLED" if filled > 0 => {
                Status::PartiallyFilled
            }
            "PENDING" | "PENDING_CANCEL" => Status::Open,
            "FILLED" => Status::Filled,
            "CANCELED" => Status::Cancelled,
            "REJECTED" if filled == 0 => Status::Rejected,
            "REJECTED" | "REPLACED" => Status::Expired,
            _ => anyhow::bail!("unsupported Toss status"),
        };
        let terminal = matches!(
            status,
            Status::Cancelled | Status::Expired | Status::Rejected
        );
        let amount = |field: &str| -> Result<Option<BrokerAmount>> {
            if ex[field].is_null() {
                return Ok(None);
            }
            Ok(Some(BrokerAmount {
                amount: decimal(ex, field)?,
                currency: "KRW".into(),
                source: format!("Toss execution.{field}"),
            }))
        };
        let update = OrderUpdate {
            broker_order_id: id.into(),
            status,
            fill_id: None,
            average_price: (filled > 0)
                .then(|| decimal(ex, "averageFilledPrice"))
                .transpose()?,
            filled,
            remaining: if terminal { 0.into() } else { left.clone() },
            cancelled_quantity: (status == Status::Cancelled).then_some(left),
            turnover: amount("filledAmount")?,
            fees: amount("commission")?,
        };
        update.validate(id, &qty)?;
        Ok(update)
    }
    async fn lookup(&self, _: &str) -> Result<Option<String>> {
        anyhow::bail!("Toss does not expose order lookup by client ID")
    }
    async fn cancel(&self, id: &str) -> Result<()> {
        order_id(id)?;
        let result = self
            .post(
                CANCEL_ORDER,
                &format!("orders/{id}/cancel"),
                &serde_json::json!({}),
            )
            .await?;
        string(&result.map_err(anyhow::Error::msg)?, "orderId")?;
        Ok(())
    }

    async fn account_identity(&self) -> Result<Identity> {
        self.bearer().await?;
        Ok(Identity::new(
            "toss",
            "production",
            self.account.key()?,
            self.account.key()?,
        ))
    }
    async fn startup_assets(&self) -> Result<StartupAssets> {
        let (stocks, buying_power) = tokio::try_join!(
            startup_component("국내 주식 평가액", self.krw_stock_value()),
            startup_component("원화 매수 가능 금액", self.krw_cash_buying_power()),
        )?;
        Ok(StartupAssets {
            canonical_account: self.account.key()?.to_owned(),
            total: stocks
                .as_ref()
                .zip(buying_power.as_ref())
                .map(|(stocks, cash)| self.total_valuation(stocks, cash))
                .transpose()?,
            positions: stocks,
            buying_power,
        })
    }

    async fn valuation(&self) -> Result<AccountValuation> {
        let stocks = self.krw_stock_value().await?;
        let cash = self.krw_cash_buying_power().await?;
        self.total_valuation(&stocks, &cash)
    }
    async fn krw_cash_buying_power(&self) -> Result<BigDecimal> {
        let funds = self.get(BUYING_POWER, &[("currency", "KRW")]).await?;
        ensure!(
            funds["currency"] == "KRW",
            "{BUYING_POWER} · 응답 통화가 KRW와 다릅니다"
        );
        let cash = decimal(&funds, "cashBuyingPower")?;
        ensure!(cash >= 0, "{BUYING_POWER} · 음수 금액 응답");
        Ok(cash)
    }
    async fn monitoring_snapshots(
        &self,
        tracked: &BTreeSet<String>,
        automatic_exit: bool,
    ) -> Result<Option<BTreeMap<String, AccountSnapshot>>> {
        Ok(Some(
            self.read_snapshots(tracked, None, automatic_exit).await?,
        ))
    }
    async fn snapshot(&self, symbol: &str) -> Result<AccountSnapshot> {
        domestic(symbol)?;
        self.read_snapshots(&BTreeSet::from([symbol.to_owned()]), Some(symbol), false)
            .await?
            .remove(symbol)
            .context("요청한 종목 잔고 누락")
    }
    async fn last_trade(&self, symbol: &str) -> Result<trading_runtime::domain::LastTrade> {
        domestic(symbol)?;
        let prices = self.get(PRICES, &[("symbols", symbol)]).await?;
        let [row] = prices.as_array().context("missing Toss prices")?.as_slice() else {
            anyhow::bail!("missing or ambiguous Toss last price");
        };
        ensure!(
            row["symbol"] == symbol && row["currency"] == "KRW",
            "unexpected Toss last price"
        );
        Ok(trading_runtime::domain::LastTrade {
            price: decimal(row, "lastPrice")?,
            traded_at: string(row, "timestamp")?.parse()?,
        })
    }
    async fn market_quote(&self, symbol: &str) -> Result<MarketQuote> {
        domestic(symbol)?;
        let book = self.get(ORDERBOOK, &[("symbol", symbol)]).await?;
        ensure!(book["currency"] == "KRW", "unexpected quote currency");
        let prices = |field| -> Result<Vec<BigDecimal>> {
            rows(&book, field)?
                .iter()
                .map(|v| decimal(v, "price"))
                .collect()
        };
        let (Some(bid), Some(ask)) = (
            prices("bids")?.into_iter().max(),
            prices("asks")?.into_iter().min(),
        ) else {
            return Ok(MarketQuote::Open(None));
        };
        Ok(MarketQuote::Open(Some(Quote {
            symbol: symbol.into(),
            observed_at: DateTime::parse_from_rfc3339(string(&book, "timestamp")?)?.to_utc(),
            bid,
            ask,
        })))
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
