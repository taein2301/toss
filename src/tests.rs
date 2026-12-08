use super::*;
use crate::mock_http::{Reply, server};
use serde_json::json;
use trading_runtime::{application::Broker, domain::OrderIntent};

fn adapter(base: String) -> Result<Toss> {
    Ok(Toss {
        base,
        http: Http::new(Duration::ZERO)?,
        stock_list_http: Http::new(Duration::ZERO)?,
        credentials: Credentials {
            client_id: "test".into(),
            client_secret: "secret".into(),
        },
        account: account_key("222"),
        seq: OnceLock::new(),
        token: TokenCache::default(),
        names: DailyStockNames::default(),
    })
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
            "startTime":now-chrono::Duration::minutes(1),"endTime":now+chrono::Duration::minutes(1)}}}}}),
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
    peer.join().unwrap();
    Ok(())
}
