use super::*;
use crate::mock_http::{Reply, server};
use serde_json::json;
use trading_runtime::{application::Broker, domain::OrderIntent};

#[test]
fn domestic_stock_valuation_uses_only_the_gross_krw_market_value() -> Result<()> {
    let holdings = json!({
        "totalPurchaseAmount":{"krw":"9000","usd":"100"},
        "marketValue":{"amount":{"krw":"10123.5","usd":"123"},
                       "amountAfterCost":{"krw":"9999","usd":"122"}}
    });
    assert_eq!(
        domestic_stock_value(&holdings)?,
        "10123.5".parse::<BigDecimal>()?
    );
    assert_eq!(
        domestic_stock_value(&json!({"marketValue":{"amount":{"krw":"0","usd":"1350"}}}))?,
        0
    );
    for items in [json!([]), json!([{"currency":"USD"}])] {
        assert_eq!(
            domestic_stock_value(
                &json!({"marketValue":{"amount":{"krw":null,"usd":"12"}},"items":items})
            )?,
            0
        );
    }
    for item in [
        json!({"currency":"KRW"}),
        json!({"currency":"EUR"}),
        json!({}),
    ] {
        assert!(
            domestic_stock_value(&json!({"marketValue":{"amount":{"usd":"12"}},"items":[item]}))
                .is_err()
        );
    }
    for invalid in [json!({"usd":"1350"}), json!({"krw":"-1"})] {
        assert!(domestic_stock_value(&json!({"marketValue":{"amount":invalid}})).is_err());
    }
    Ok(())
}

#[test]
fn cash_only_and_invested_accounts_record_the_same_krw_total_basis() -> Result<()> {
    let broker = adapter(String::new())?;
    broker.account.verify("222")?;
    for (stocks, cash, total) in [
        (0, 326153, 326153),
        (32100, 4321, 36421),
        (123, 0, 123),
        (0, 0, 0),
    ] {
        let value = broker.total_valuation(&stocks.into(), &cash.into())?;
        assert_eq!(value.equity, total);
        assert_eq!(value.currency, "KRW");
        assert_eq!(
            value.source,
            "Toss holdings.marketValue.amount.krw + KRW buying-power.cashBuyingPower"
        );
    }
    Ok(())
}

pub(super) fn adapter(base: String) -> Result<Toss> {
    Ok(Toss {
        base,
        http: Http::new(Duration::ZERO)?,
        stock_list_http: Http::new(Duration::ZERO)?,
        credentials: Credentials {
            client_id: "test".into(),
            client_secret: "secret".into(),
        },
        account: AccountPin::new(Some(account_key("222"))),
        seq: OnceLock::new(),
        token: TokenCache::default(),
        shared_tokens: None,
        names: DailyStockNames::default(),
    })
}

#[tokio::test]
async fn reads_domestic_holdings_and_krw_buying_power_for_the_selected_account() -> Result<()> {
    let (base, peer) = server(vec![
        Reply::ok(
            "POST /oauth2/token",
            json!({"access_token":"token","expires_in":600}),
        ),
        Reply::ok(
            "GET /api/v1/accounts",
            json!({"result":[{"accountNo":"222","accountType":"BROKERAGE","accountSeq":2}]}),
        ),
        Reply {
            contains: &["x-tossinvest-account: 2", "authorization: Bearer token"],
            ..Reply::ok(
                "GET /api/v1/holdings",
                json!({"result":{"marketValue":{"amount":{"krw":"32100","usd":"75"}}}}),
            )
        },
        Reply {
            contains: &["x-tossinvest-account: 2", "authorization: Bearer token"],
            ..Reply::ok(
                "GET /api/v1/buying-power?currency=KRW",
                json!({"result":{"currency":"KRW","cashBuyingPower":"4321"}}),
            )
        },
        Reply::ok(
            "GET /api/v1/buying-power?currency=KRW",
            json!({"result":{"currency":"USD","cashBuyingPower":"135"}}),
        ),
    ]);
    let broker = adapter(base)?;
    let value = broker.valuation().await?;
    assert_eq!(value.canonical_account, account_key("222"));
    assert_eq!(value.currency, "KRW");
    assert_eq!(value.equity, 36421);
    assert!(value.source.contains("cashBuyingPower"));
    assert!(broker.krw_cash_buying_power().await.is_err());
    peer.join().unwrap();
    Ok(())
}

#[tokio::test]
async fn oauth_and_order_errors_keep_separate_http_and_native_codes() -> Result<()> {
    let (base, peer) = server(vec![Reply {
        status: 401,
        ..Reply::ok(
            "POST /oauth2/token",
            json!({"error":"invalid_client","error_description":"private token"}),
        )
    }]);
    let error = adapter(base)?.bearer().await.unwrap_err();
    assert!(error.is::<FatalBrokerError>());
    assert_eq!(
        error.to_string(),
        r#"토스 POST=/oauth2/token (접근 토큰 발급) · HTTP 401 error="invalid_client""#
    );
    peer.join().unwrap();
    let (base, peer) = server(vec![
        Reply::ok(
            "POST /oauth2/token",
            json!({"access_token":"token","expires_in":600}),
        ),
        Reply::ok(
            "GET /api/v1/accounts",
            json!({"result":[{"accountNo":"222","accountType":"BROKERAGE","accountSeq":2}]}),
        ),
        Reply {
            status: 422,
            ..Reply::ok(
                "POST /api/v1/orders",
                json!({"error":{"code":"Unlisted-001","message":"private account"}}),
            )
        },
    ]);
    let error = adapter(base)?
        .post(PLACE_ORDER, PLACE_ORDER.id, &json!({}))
        .await
        .unwrap_err();
    assert!(
        format!("{error:#}")
            .contains(r#"토스 POST=orders (주문 접수) · HTTP 422 error.code="Unlisted-001""#)
    );
    peer.join().unwrap();
    Ok(())
}

#[tokio::test]
async fn korean_stock_names_resolve_across_domestic_markets_only() -> Result<()> {
    for (other_code, ambiguous) in [("064400", false), ("000001", true)] {
        let (base, peer) = server(vec![
            Reply::ok(
                "POST /oauth2/token",
                json!({"access_token":"token","expires_in":600}),
            ),
            Reply::ok(
                "GET /api/v1/accounts",
                json!({"result":[{"accountNo":"222","accountType":"BROKERAGE","accountSeq":2}]}),
            ),
            Reply::ok(
                "GET /api/v1/stocks/all?market=KOSPI",
                json!({"result":[{"symbol":"064400","name":"LG씨엔에스"}]}),
            ),
            Reply::ok("GET /api/v1/stocks/all?market=KOSDAQ", json!({"result":[]})),
            Reply::ok(
                "GET /api/v1/stocks/all?market=KR_ETC",
                json!({"result":[{"symbol":other_code,"name":"엘지씨엔에스"}]}),
            ),
        ]);
        let broker = adapter(base)?;
        assert_eq!(broker.resolve_symbol("064400").await?, "064400");
        let result = broker.resolve_symbol("엘지씨엔에스").await;
        assert_eq!(broker.symbol_label("064400"), "064400(LG씨엔에스)");
        if ambiguous {
            assert!(result.unwrap_err().to_string().contains("여러 개"));
        } else {
            assert_eq!(result?, "064400");
        }
        peer.join().unwrap();
    }
    Ok(())
}

#[tokio::test]
async fn pinned_account_places_whole_share_market_order_and_observes_fill() -> Result<()> {
    let mut token = Reply::ok(
        "POST /oauth2/token",
        json!({"access_token":"token","expires_in":600}),
    );
    token.contains = &["grant_type=client_credentials", "client_secret=secret"];
    let accounts = Reply::ok(
        "GET /api/v1/accounts",
        json!({"result":[
        {"accountNo":"111","accountType":"BROKERAGE","accountSeq":1},
        {"accountNo":"222","accountType":"BROKERAGE","accountSeq":2}]}),
    );
    let mut holdings = Reply::ok(
        "GET /api/v1/holdings?symbol=005930",
        json!({"result":{"items":[{"symbol":"005930","currency":"KRW","quantity":"10","averagePurchasePrice":"70000.15"}]}}),
    );
    holdings.contains = &["x-tossinvest-account: 2", "authorization: Bearer token"];
    let sellable = Reply::ok(
        "GET /api/v1/sellable-quantity?symbol=005930",
        json!({"result":{"sellableQuantity":"7"}}),
    );
    let orders = Reply::ok(
        "GET /api/v1/orders?status=OPEN&symbol=005930",
        json!({"result":{"hasNext":false,"orders":[{"symbol":"005930","currency":"KRW","orderId":"opaque","quantity":"5","execution":{"filledQuantity":"2"}}]}}),
    );
    let mut post = Reply::ok(
        "POST /api/v1/orders",
        json!({"result":{"orderId":"native","clientOrderId":"unit"}}),
    );
    post.contains = &[
        "x-tossinvest-account: 2",
        r#""orderType":"MARKET""#,
        r#""quantity":"1""#,
        r#""side":"SELL""#,
    ];
    let fill = Reply::ok(
        "GET /api/v1/orders/native",
        json!({"result":{"orderId":"native","orderType":"MARKET","currency":"KRW","quantity":"1","status":"FILLED","execution":{"filledQuantity":"1","averageFilledPrice":"71000","filledAmount":"71000","commission":"9"}}}),
    );
    let (base, peer) = server(vec![
        token,
        accounts,
        holdings,
        sellable,
        orders,
        Reply::ok(
            "GET /api/v1/prices?symbols=005930",
            json!({"result":[{"symbol":"005930","currency":"KRW","lastPrice":"70001","timestamp":"2026-12-08T10:00:00+09:00"}]}),
        ),
        post,
        fill,
    ]);
    let broker = adapter(base)?;
    broker.account_identity().await?;
    let s = broker.snapshot("005930").await?;
    assert_eq!(s.holding, 10);
    assert_eq!(s.acquisition_cost, Some("700001.5".parse()?));
    let trade = broker.last_trade("005930").await?;
    assert_eq!(trade.price, 70001);
    assert_eq!(
        trade.traded_at,
        "2026-12-08T01:00:00Z".parse::<DateTime<Utc>>()?
    );
    assert_eq!(s.available, Some(7.into()));
    assert_eq!(s.open_orders[0].remaining, 3);
    let intent: OrderIntent = serde_json::from_value(
        json!({"client_order_id":"unit","kind":"LIMIT","side":"SELL","symbol":"005930","currency":"KRW","quantity":"1","limit_price":"70000"}),
    )?;
    assert!(matches!(
        broker.submit(&intent).await?,
        trading_runtime::application::SubmitOutcome::Blocked(_)
    ));
    let market = OrderIntent {
        kind: Kind::Market,
        limit_price: None,
        ..intent
    };
    assert_eq!(
        broker.submit(&market).await?,
        SubmitOutcome::Accepted("native".into())
    );
    assert_eq!(broker.fetch("native").await?.status, Status::Filled);
    peer.join().unwrap();
    Ok(())
}

#[tokio::test]
async fn market_buy_checks_the_requested_listing_and_current_trading_status() -> Result<()> {
    let now = Utc::now();
    let close = now + chrono::Duration::seconds(4);
    let listing = "GET /api/v1/stocks?symbols=000660";
    let stock = |suspended| {
        json!({"result":[{"symbol":"000660","currency":"KRW","status":"ACTIVE",
        "koreanMarketDetail":{"krxTradingSuspended":suspended,"nxtSupported":false,"nxtTradingSuspended":null}}]})
    };
    let (base, peer) = server(vec![
        Reply::ok(
            "POST /oauth2/token",
            json!({"access_token":"token","expires_in":600}),
        ),
        Reply::ok(
            "GET /api/v1/accounts",
            json!({"result":[{"accountNo":"222","accountType":"BROKERAGE","accountSeq":2}]}),
        ),
        Reply::ok(listing, stock(true)),
        Reply::ok(listing, stock(false)),
        Reply::ok(
            "GET /api/v1/market-calendar/KR",
            json!({"result":{"today":{"integrated":{"regularMarket":{
            "startTime":now-chrono::Duration::minutes(1),"endTime":close}}}}}),
        ),
        Reply::ok(
            "GET /api/v1/price-limits?symbol=000660",
            json!({"result":{"currency":"KRW","upperLimitPrice":"10000"}}),
        ),
        Reply::ok(
            "GET /api/v1/buying-power?currency=KRW",
            json!({"result":{"currency":"KRW","cashBuyingPower":"30500"}}),
        ),
        Reply::ok(
            "GET /api/v1/commissions",
            json!({"result":[{"marketCountry":"KR","commissionRate":"0.00015"}]}),
        ),
        Reply::ok(
            "GET /api/v1/orderbook?symbol=000660",
            json!({"result":{"currency":"KRW","timestamp":now,
            "bids":[{"price":"8900"}],"asks":[{"price":"9000"}]}}),
        ),
    ]);
    let broker = adapter(base)?;
    let buy = OrderIntent {
        client_order_id: "buy".into(),
        side: Side::Buy,
        kind: Kind::Market,
        symbol: "000660".into(),
        currency: "KRW".into(),
        quantity: 1.into(),
        limit_price: None,
    };
    assert!(
        broker
            .terms(&buy, None)
            .await
            .unwrap_err()
            .to_string()
            .contains("거래 가능한 국내주식")
    );
    let terms = broker.terms(&buy, None).await?;
    assert_eq!(terms.symbol, "000660");
    assert_eq!(terms.available_quantity, 3);
    assert_eq!(terms.valid_until, close);
    peer.join().unwrap();
    Ok(())
}

#[tokio::test]
async fn automatic_registration_requires_exactly_one_brokerage_account() -> Result<()> {
    let one = json!({"accountNo":"00123","accountType":"BROKERAGE","accountSeq":7});
    let other = json!({"accountNo":"00456","accountType":"BROKERAGE","accountSeq":9});
    for (accounts, unique) in [
        (vec![one.clone(), other], false),
        (vec![one], true),
        (vec![], false),
    ] {
        let (base, peer) = server(vec![
            Reply::ok(
                "POST /oauth2/token",
                json!({"access_token":"token","expires_in":600}),
            ),
            Reply::ok("GET /api/v1/accounts", json!({"result":accounts})),
        ]);
        let mut broker = adapter(base)?;
        broker.account = AccountPin::default();
        let result = broker.account_identity().await;
        if unique {
            assert_eq!(result?.canonical_account, account_key("00123"));
            assert_eq!(broker.seq.get(), Some(&7));
        } else {
            assert!(result.is_err());
            assert!(broker.account.selected().is_none());
        }
        peer.join().unwrap();
    }
    Ok(())
}

#[tokio::test]
async fn startup_assets_sum_krw_components_only_when_both_are_known() -> Result<()> {
    for (holdings, funds, positions, buying_power) in [
        (
            json!({"krw":"4500"}),
            json!("700"),
            Some(4500.into()),
            Some(700.into()),
        ),
        (
            json!({"krw":"0"}),
            json!("326153"),
            Some(0.into()),
            Some(326153.into()),
        ),
        (json!({}), json!("0"), None, Some(0.into())),
        (json!({"krw":"100"}), Value::Null, Some(100.into()), None),
    ] {
        let (base, peer) = server(vec![
            Reply::ok(
                "POST /oauth2/token",
                json!({"access_token":"token","expires_in":600}),
            ),
            Reply::ok(
                "GET /api/v1/accounts",
                json!({"result":[{"accountNo":"222","accountType":"BROKERAGE","accountSeq":2}]}),
            ),
            Reply::ok(
                "GET /api/v1/holdings",
                json!({"result":{"marketValue":{"amount":holdings}}}),
            ),
            Reply::ok(
                "GET /api/v1/buying-power?currency=KRW",
                json!({"result":{"currency":"KRW","cashBuyingPower":funds}}),
            ),
        ]);
        let mut broker = adapter(base)?;
        broker.http = Http::new(Duration::from_millis(30))?;
        let assets = broker.startup_assets().await?;
        assert_eq!(
            assets.total.map(|v| v.equity),
            positions
                .as_ref()
                .zip(buying_power.as_ref())
                .map(|(stock, cash)| stock + cash)
        );
        assert_eq!(assets.positions, positions);
        assert_eq!(assets.buying_power, buying_power);
        peer.join().unwrap();
    }
    Ok(())
}

#[tokio::test]
async fn other_market_exposures_do_not_block_or_enter_this_portfolio() -> Result<()> {
    let (base, peer) = server(vec![
        Reply::ok(
            "POST /oauth2/token",
            json!({"access_token":"token","expires_in":600}),
        ),
        Reply::ok(
            "GET /api/v1/accounts",
            json!({"result":[{"accountNo":"222","accountType":"BROKERAGE","accountSeq":2}]}),
        ),
        Reply::ok(
            "GET /api/v1/orders?status=OPEN",
            json!({"result":{"hasNext":false,"orders":[{"currency":"USD"}]}}),
        ),
        Reply::ok(
            "GET /api/v1/conditional-orders?status=OPEN",
            json!({"result":{"hasNext":true,"nextCursor":"next","conditionalOrders":[{"market":"US"}]}}),
        ),
        Reply::ok(
            "GET /api/v1/conditional-orders?status=OPEN&cursor=next",
            json!({"result":{"hasNext":false,"conditionalOrders":[]}}),
        ),
        Reply::ok(
            "GET /api/v1/holdings",
            json!({"result":{"items":[{"symbol":"AAPL","quantity":"25","currency":"USD"},{"symbol":"005930","quantity":"2","currency":"KRW"}]}}),
        ),
        Reply::ok(
            "GET /api/v1/orders?status=OPEN",
            json!({"result":{"hasNext":false,"orders":[{"currency":"KRW"}]}}),
        ),
    ]);
    let broker = adapter(base)?;
    assert_eq!(
        broker.inventory().await?,
        std::collections::BTreeMap::from([("005930".to_owned(), 2.into())])
    );
    assert!(broker.inventory().await.is_err());
    peer.join().unwrap();
    Ok(())
}

#[tokio::test]
async fn processes_sharing_a_client_issue_one_token_and_pin_accounts_independently() -> Result<()> {
    let url = std::env::var(trading_runtime::config::INTEGRATION_DATABASE_URL)?;
    let pool = sqlx::PgPool::connect(&url).await?;
    let mut tx = pool.begin().await?;
    sqlx::raw_sql(include_str!("../migrations/0014_shared_toss_token.sql"))
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let client_id: String = sqlx::query_scalar("SELECT gen_random_uuid()::text")
        .fetch_one(&pool)
        .await?;
    let accounts = json!({"result":[{"accountNo":"222","accountType":"BROKERAGE","accountSeq":2}]});
    let (base, peer) = server(vec![
        Reply::ok(
            "POST /oauth2/token",
            json!({"access_token":"shared-test","expires_in":600}),
        ),
        Reply::ok("GET /api/v1/accounts", accounts.clone()),
        Reply::ok("GET /api/v1/accounts", accounts),
    ]);
    let mut first = adapter(base.clone())?;
    let mut second = adapter(base)?;
    for broker in [&mut first, &mut second] {
        broker.credentials.client_id = client_id.clone();
        broker.shared_tokens = Some(pool.clone());
    }
    let (a, b) = tokio::try_join!(first.bearer(), second.bearer())?;
    assert_eq!(a, b);
    assert_eq!(first.seq.get(), Some(&2));
    assert_eq!(second.seq.get(), Some(&2));
    first.invalidate("obsolete").await?;
    assert_eq!(first.shared_token().await?.bearer, b);
    second.invalidate(&b).await?;
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM toss_auth.oauth_tokens WHERE client_key=$1")
            .bind(account_key(&client_id))
            .fetch_one(&pool)
            .await?;
    assert_eq!(count, 0);
    peer.join().unwrap();
    Ok(())
}

#[tokio::test]
async fn monitoring_groups_twenty_holdings_and_open_orders_in_two_asset_requests() -> Result<()> {
    let symbol = |i: u8| format!("{i:06}");
    let mut items:Vec<_>=(0..20).map(|i|json!({"symbol":symbol(i),"currency":"KRW","quantity":"2","averagePurchasePrice":"3"})).collect();
    items.push(json!({"symbol":"AAPL","currency":"USD","quantity":"4"}));
    let open = json!([{"symbol":symbol(1),"currency":"KRW","orderId":"first","quantity":"5","execution":{"filledQuantity":"2"}},
            {"symbol":"AAPL","currency":"USD","orderId":"other"}]);
    let (base, peer) = server(vec![
        Reply::ok(
            "POST /oauth2/token",
            json!({"access_token":"token","expires_in":600}),
        ),
        Reply::ok(
            "GET /api/v1/accounts",
            json!({"result":[{"accountNo":"222","accountType":"BROKERAGE","accountSeq":2}]}),
        ),
        Reply::ok("GET /api/v1/holdings", json!({"result":{"items":items}})),
        Reply::ok(
            "GET /api/v1/orders?status=OPEN",
            json!({"result":{"hasNext":false,"orders":open}}),
        ),
    ]);
    let snapshots = adapter(base)?
        .monitoring_snapshots(&BTreeSet::from([symbol(24)]), true)
        .await?
        .unwrap();
    assert_eq!(snapshots.len(), 21);
    assert_eq!(snapshots[&symbol(1)].open_orders.len(), 1);
    assert_eq!(snapshots[&symbol(1)].acquisition_cost, Some(6.into()));
    assert!(snapshots[&symbol(2)].open_orders.is_empty());
    assert_eq!(snapshots[&symbol(24)].holding, 0);
    peer.join().unwrap();
    Ok(())
}

#[tokio::test]
async fn monitoring_requests_sellable_quantity_only_for_an_enabled_single_position_exit()
-> Result<()> {
    let holdings = || {
        Reply::ok(
            "GET /api/v1/holdings",
            json!({"result":{"items":[{"symbol":"005930","currency":"KRW","quantity":"3","averagePurchasePrice":"2"}]}}),
        )
    };
    let orders = || {
        Reply::ok(
            "GET /api/v1/orders?status=OPEN",
            json!({"result":{"hasNext":false,"orders":[]}}),
        )
    };
    let (base, peer) = server(vec![
        Reply::ok(
            "POST /oauth2/token",
            json!({"access_token":"token","expires_in":600}),
        ),
        Reply::ok(
            "GET /api/v1/accounts",
            json!({"result":[{"accountNo":"222","accountType":"BROKERAGE","accountSeq":2}]}),
        ),
        holdings(),
        orders(),
        holdings(),
        Reply::ok(
            "GET /api/v1/sellable-quantity?symbol=005930",
            json!({"result":{"sellableQuantity":"2"}}),
        ),
        orders(),
    ]);
    let broker = adapter(base)?;
    for (enabled, expected) in [(false, None), (true, Some(2.into()))] {
        let snapshots = broker
            .monitoring_snapshots(&BTreeSet::new(), enabled)
            .await?
            .unwrap();
        assert_eq!(snapshots["005930"].holding, 3);
        assert_eq!(snapshots["005930"].available, expected);
    }
    peer.join().unwrap();
    Ok(())
}
