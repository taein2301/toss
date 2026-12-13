use super::Toss;
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use tokio::time::{Duration, Instant, sleep_until};
use trading_runtime::{
    adapters::{
        live::{decimal, rows, string},
        websocket::{Socket, reconnect},
    },
    application::realtime::Realtime,
    domain::{LastTrade, Quote},
};

const URL: &str = "wss://openapi-ws.tossinvest.com/ws/v1";

fn subscription(account: &str, symbols: &[String]) -> Value {
    // One account topic plus a trade and a book topic per symbol, 100 topics per socket.
    const MARKET_SYMBOLS: usize = (100 - 1) / 2;
    let symbols = &symbols[..symbols.len().min(MARKET_SYMBOLS)];
    let mut channels = vec![json!({"type":"personal:order","codes":[account]})];
    if !symbols.is_empty() {
        for channel in ["trade:kr", "orderbook:kr"] {
            channels.push(json!({"type":channel,"codes":symbols}));
        }
    }
    Value::Array(channels)
}

fn message(feed: &Realtime, topic: &str, account: &str, data: &Value) -> Result<()> {
    if let Some(seq) = topic.strip_prefix("personal:order:") {
        ensure!(
            seq == account && data["accountSeq"] == account,
            "토스 WebSocket 주문 계좌 불일치"
        );
        if data["order"]["currency"] != "USD" {
            feed.account_changed();
        }
    } else if let Some(symbol) = topic.strip_prefix("trade:kr:") {
        ensure!(data["currency"] == "KRW", "토스 체결 통화 오류");
        feed.trade(
            symbol,
            LastTrade {
                price: decimal(data, "price")?,
                traded_at: string(data, "timestamp")?.parse()?,
            },
        );
    } else if let Some(symbol) = topic.strip_prefix("orderbook:kr:") {
        ensure!(data["currency"] == "KRW", "토스 호가 통화 오류");
        let best = |field: &str| -> Result<Vec<_>> {
            rows(data, field)?
                .iter()
                .map(|v| decimal(v, "price"))
                .collect()
        };
        let bid = best("bids")?.into_iter().max().unwrap_or_default();
        let ask = best("asks")?.into_iter().min().unwrap_or_default();
        feed.quote(Quote {
            symbol: symbol.into(),
            observed_at: string(data, "timestamp")?.parse()?,
            bid,
            ask,
        });
    }
    Ok(())
}

async fn session(broker: &Toss, feed: &Realtime, url: &str) -> Result<()> {
    let token = broker.bearer().await?;
    let account = broker.seq.get().context("토스 계좌 미확인")?.to_string();
    let mut socket = match Socket::open(url, Some(&token)).await {
        Err(error) if error.is::<trading_runtime::adapters::websocket::Unauthorized>() => {
            broker.invalidate(&token).await?;
            return Err(error);
        }
        result => result?,
    };
    let mut symbols = feed.subscriptions();
    let mut first_ack = true;
    loop {
        let request = subscription(&account, &symbols.borrow_and_update());
        socket.json(&request).await?;
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut awaiting_ack = true;
        loop {
            tokio::select! {
                _ = sleep_until(deadline), if awaiting_ack => bail!("토스 WebSocket 구독 확인 시간 초과"),
                changed = symbols.changed(), if !awaiting_ack => {changed?; break;}
                value = socket.read() => {
                    let value = value?;
                    match value["type"].as_str() {
                        Some("subscriptions") => {
                            ensure!(rows(&value, "subscribed")?.iter().any(|s| s.as_str()
                                .and_then(|s| s.strip_prefix("personal:order:")) == Some(account.as_str())),
                                "토스 WebSocket 계좌 구독 거절");
                            let rejected = rows(&value, "rejected")?.len();
                            if rejected > 0 {
                                log::warn!("토스 WebSocket 시세 구독 거절 · {rejected}건");
                            }
                            awaiting_ack = false;
                            if first_ack {
                                log::info!("토스 WebSocket 구독 완료");
                                feed.account_changed();
                                first_ack = false;
                            }
                        }
                        Some("message") => message(feed, string(&value, "topic")?, &account, &value["data"])?,
                        Some("error") if value["error"]["code"] == "auth-revoked" => {
                            broker.invalidate(&token).await?;
                            bail!("토스 WebSocket 접근 토큰 만료");
                        }
                        Some("error") => bail!("토스 WebSocket 서버 오류"),
                        _ => (),
                    }
                }
            }
        }
    }
}

pub(super) async fn run(broker: &Toss, feed: &Realtime) -> Result<()> {
    reconnect(
        "토스",
        async || session(broker, feed, URL).await,
        || feed.clear_market(),
    )
    .await
}

#[cfg(test)]
#[path = "../tests/support/ws_peer.rs"]
mod peer;

#[cfg(test)]
mod tests {
    use super::{peer::Peer, *};
    use crate::broker::tests::adapter;
    use chrono::Utc;
    use tokio::net::TcpListener;
    use trading_runtime::adapters::live::Token;

    #[test]
    fn large_watchlists_preserve_the_account_subscription() {
        let symbols = (0..250).map(|n| format!("{n:06}")).collect::<Vec<_>>();
        let request = subscription("2", &symbols);
        assert!(request[0]["type"] == "personal:order");
        assert_eq!(request[1]["codes"].as_array().unwrap().len(), 49);
        assert_eq!(request[1]["codes"], request[2]["codes"]);
    }

    #[tokio::test]
    async fn subscribes_to_held_symbols_and_wakes_only_for_the_pinned_account() -> Result<()> {
        let broker = adapter(String::new())?;
        broker.seq.set(2).unwrap();
        broker
            .token
            .get(async || {
                Ok(Token {
                    bearer: "local".into(),
                    expires: Utc::now() + chrono::Duration::hours(1),
                })
            })
            .await?;
        let feed = Realtime::default();
        feed.set_symbols(vec!["005930".into()]);
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("ws://{}", listener.local_addr()?);
        let peer = async {
            let mut peer = Peer::accept(&listener).await?;
            assert_eq!(peer.authorization.as_deref(), Some("Bearer local"));
            assert_eq!(
                peer.read().await?,
                json!([
                    {"type":"personal:order","codes":["2"]},{"type":"trade:kr","codes":["005930"]},
                    {"type":"orderbook:kr","codes":["005930"]}
                ])
            );
            peer.send(json!({"type":"subscriptions","subscribed":["personal:order:2","trade:kr:005930","orderbook:kr:005930"],"rejected":[]})).await?;
            feed.order_notification().await;
            peer.send(json!({"type":"message","topic":"trade:kr:005930","data":{"price":"101","timestamp":Utc::now(),"currency":"KRW"}})).await?;
            peer.send(json!({"type":"message","topic":"orderbook:kr:005930","data":{"bids":[{"price":"100"}],"asks":[{"price":"102"}],"timestamp":Utc::now(),"currency":"KRW"}})).await?;
            peer.send(json!({"type":"message","topic":"personal:order:2","data":{"accountSeq":"2","event":"FILL"}})).await?;
            feed.order_notification().await;
            assert_eq!(feed.last_trade("005930").unwrap().price, 101);
            assert_eq!(feed.last_quote("005930").unwrap().ask, 102);
            feed.set_symbols(vec![]);
            assert_eq!(
                peer.read().await?,
                json!([{"type":"personal:order","codes":["2"]}])
            );
            assert!(feed.last_trade("005930").is_none());
            assert!(message(&feed, "personal:order:3", "2", &json!({"accountSeq":"3"})).is_err());
            Ok::<(), anyhow::Error>(())
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                result = peer => result,
                result = session(&broker, &feed, &url) => result.and(Err(anyhow::anyhow!("client exited"))),
            }
        }).await??;
        Ok(())
    }
}
