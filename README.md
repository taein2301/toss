# toss

토스증권 국내주식용 Rust 거래 서비스다. Telegram과 로컬 API에서 종목명이나 코드를 받아 국내주식 한 종목을 운용한다. 미국주식 보유분과 달러 주문은 국내 주문 대상에서 제외한다. 주문과 체결 상태는 PostgreSQL에 보관한다.

**기본 매매 설정은 실매수·실매도 허용, 손절 3%, 익절 10%다.** 계좌에 보유분이 있으면 Telegram 메시지 없이도 시장가 매도가 발생할 수 있다. 조회만 확인하려면 기동 전에 [config.yaml](config.yaml)의 `trading.buy_enabled`와 `trading.sell_enabled`를 모두 `false`로 설정한다.

[Telegram 메시지 발송 조건과 예시](docs/telegram-messages.md)에서 매수·매도 체결, 종목 교체와 손절·익절 알림 및 `전일평가액 : 확인불가` 등 계좌 보고의 표시 형식을 확인할 수 있다.

토스증권 WebSocket에서 국내주식 체결가·호가와 계좌 주문 이벤트를 받습니다. 손절·익절 조건을 감지하면 주문 직전에 REST로 가격과 계좌 상태를 다시 확인합니다. 연결이 끊기면 REST 조회로 감시를 이어가고, 재연결 시 주문과 잔고를 대조합니다.

## 토스 미국주식과 인증 토큰 공유

국내 서비스에서 먼저 `./scripts/init-db.sh`로 `0014_shared_toss_token.sql`을 적용한다. `toss-us`의 기본 설정에서는 두 서비스의 `TOSS_DATABASE_URL`이 같은 국내 DB를 가리켜야 한다. 미국 주문 원장은 `TOSS_US_DATABASE_URL`의 별도 DB에 저장한다.

같은 API 클라이언트를 쓰면 두 서비스가 `toss_auth.oauth_tokens`에서 토큰 발급을 조율한다. 클라이언트 ID는 해시로 저장하지만 **접근 토큰은 만료 시각과 함께 평문으로 저장한다.** 마이그레이션은 테이블의 `PUBLIC` 권한을 회수한다. 별도 DB 역할을 쓰는 경우 해당 역할에만 `toss_auth` 스키마의 `USAGE`와 이 테이블의 `SELECT`, `INSERT`, `UPDATE`, `DELETE` 권한을 부여한다. DB 백업과 덤프에도 같은 접근 제한을 적용한다. [토스증권 인증 FAQ](https://openapi.tossinvest.com/openapi-docs/faq.md)

## 주문과 보고 운영 요약

| 확인할 내용 | 동작과 기록 위치 |
| --- | --- |
| 로컬 매수·매도 | `POST /buy`는 종목과 주문 가능 금액을 기준으로 시장가 매수를 요청한다. `POST /sell`은 단일 보유 종목의 시장가 전량 매도를 요청한다. 호출 방법과 미확정 응답 처리는 [로컬 주문 API 명세](docs/local-order-api.md)를 참고한다. |
| 체결 알림 | 정상 주문 접수와 일반 주문 추적은 서비스 로그에 남긴다. `full` 모드의 매수·매도 체결은 텔레그램으로 보내며, API 주문의 체결 사유는 매수·매도 모두 `API 요청`이다. [텔레그램 메시지 예시](docs/telegram-messages.md) |
| 08:40 일일 보고 | 서울 시각 기준 전일 08:40 회차와 비교한다. 해당 분에 검증한 평가액을 DB에 저장하고, 보고서 생성 중 재시작되면 저장한 값을 다시 읽는다. 전일 자료가 없으면 비교 사유를 표시한다. |
| 자정 결산 | 한국 날짜별 체결 건수·금액·수수료와 시작·마감 평가액은 [대시보드 일일 결산](#대시보드-일일-결산)에서 조회한다. |

macOS 작업공간 루트에서 이 서비스만 재기동하려면 `./restart.sh toss`, 전체를 재기동하려면 `./restart.sh all`을 실행한다. 이 서비스는 `org.trading.toss.prod` LaunchAgent가 등록돼 있거나 `~/Library/LaunchAgents/org.trading.toss.prod.plist`가 있어야 한다. 스크립트는 새 PID와 `~/logs/toss.log`의 새 기동 완료 기록을 최대 90초간 확인한다. 시간 초과 시 로그와 `./run.sh ctl status`를 먼저 확인한다.

## 계좌 없이 실행 확인

Rust 2024와 Cargo를 사용하는 Unix 환경에서 실행한다.

```sh
cargo run --locked -- --help
cargo run --locked --features fixture-broker -- replay-quotes --symbol TEST --input docs/fixtures/market-quotes.jsonl
```

예제 호가 네 건의 `valid` 값은 순서대로 `true, false, false, true`다. 이 명령에는 DB와 계좌 자격 정보가 필요 없다.

## 실행 로그

`config.yaml`의 `logging` 설정은 서비스 시작 시 읽습니다. 로그 레벨은 `--verbose`(DEBUG), `--log-level`, `logging.level`, 기존 `app.log_level` 순서로 적용합니다.
`format`에는 `{message}`, `{level}`, `{time}`, `{time:YYYY-MM-DD HH:mm:ss.SSS}`를 쓸 수 있습니다. 예를 들어 `'[{time:HH:mm:ss}][{level}] {message}'`는 `[09:00:00][INFO] 서비스 시작`으로 표시합니다. 중괄호 자체는 `{{`와 `}}`로 씁니다.

텔레그램 명령을 받으면 수신한 내용과 생성한 답장을 INFO로 기록합니다. 발신이 성공하면 텔레그램이 반환한 메시지 번호를, 실패하면 오류를 기록합니다.

서비스는 터미널과 `~/logs/<앱 이름>.log`에 기록합니다. `rotation: "00:00"`은 해당 로컬 시각 이후 첫 기록에서, `rotation: "100 MB"`는 다음 기록을 쓰면 지정 크기를 넘을 때 파일을 교체합니다. `KB/MB/GB`는 1000 단위, `KiB/MiB/GiB`는 1024 단위입니다. 같은 날짜의 보관본에는 일련번호가 붙습니다. `retention: "5 days"`이면 기동·회전 시 로컬 날짜 기준으로 5일보다 오래된 해당 앱의 보관본을 삭제합니다. 일·주 단위를 지정할 수 있고 생략하면 보관본을 유지합니다.

`full` 모드의 체결 알림은 종목 코드와 이름 아래에 사유, 누적 매매금액, 수수료, 현재평가액을 표시합니다. 매도에는 수수료·세금 전 실현손익, 수익률(📈 상승·📉 하락·➖ 보합), 보유시간도 표시합니다. 주문번호는 서비스 로그에서 확인할 수 있습니다.

## 로컬 시장가 주문 API

[API 명세서](docs/local-order-api.md)에서 요청 필드, 응답 상태, 오류 코드와 cURL 예시를 확인할 수 있다.

기본 설정으로 서비스를 시작하면 `127.0.0.1:18772`에서 소유자 전용 Bearer 토큰으로 주문을 받는다. `config.yaml`의 `local_api_port`로 포트를 지정한다. 이 항목을 생략하면 HTTP API를 끈다. 포트 변경은 재시작할 때 적용한다.

| 호출 | 동작 |
| --- | --- |
| `POST /buy` | JSON 본문의 `symbol`로 종목을 지정한다. 주문 가능 금액 전액으로 시장가 매수를 요청한다. 기존에 다른 한 종목을 보유했다면 먼저 전량 매도하고 전량 체결과 빈 잔고를 확인한 뒤 새 종목을 매수한다. 같은 종목을 이미 보유하면 추가 매수 없이 응답한다. |
| `POST /sell` | 본문 없이 호출한다. 보유 중인 한 종목을 시장가로 전량 매도한다. 단일 시장가 주문이 진행 중이면 기존 교체 매수를 해제하고 체결 결과에 따라 남은 수량을 정리한다. 빈 계좌에서는 주문을 생성하지 않는다. |

다음은 실계좌 서비스에 주문을 요청하는 두 가지 독립된 호출 예시다.

```sh
curl --header @state/prod/.control/toss.http-header --json '{"symbol":"064400"}' http://127.0.0.1:18772/buy
```

```sh
curl --header @state/prod/.control/toss.http-header -X POST http://127.0.0.1:18772/sell
```

응답은 JSON이다. `202 accepted`의 `order_id`는 현재 접수한 주문번호이며, 교체 매수에서는 먼저 접수한 매도 주문번호다. `202 pending`은 기존 주문의 결과를 기다리는 상태이고 `200 unchanged`는 추가 주문이 없는 상태다. 계좌 상태나 매매 설정으로 요청을 거절하면 `409`를 반환한다. 여러 종목을 보유한 계좌에는 기존 단일 종목 운용 제한을 적용한다. `unknown` 응답이나 연결 끊김이 발생하면 다시 호출하기 전에 주문 내역을 확인한다.

## 실계좌 연결

업그레이드 전에는 기존 프로세스를 중지하고 주문 이력이 있는 DB와 스키마를 확인한다. 새 스키마에 주문 원장이 없고 `<스키마>_prod` 또는 `jatt_<스키마>_prod`에 기존 주문 원장이 있으면 기동을 중단한다. 기존 원장과 미확정 주문을 보존한 상태로 이전해야 한다.

`JATT_OBSERVE_ONLY`가 `0` 이외의 값으로 설정되어 있거나 `strategy.telegram_market_buy: false`가 남아 있으면 기동을 중단한다. 조회만 하려면 `trading.buy_enabled`와 `trading.sell_enabled`를 모두 `false`로 지정한 뒤 이전 설정을 제거한다.

1. 처음 설정할 때만 `.env.example`을 `.env`로 복사하고 권한을 `chmod 600 .env`로 제한한다. `TOSS_CREDENTIALS`에는 토스증권 API 키 JSON, `TOSS_DATABASE_URL`에는 PostgreSQL 접속 주소를 넣는다. 기본 설정은 Telegram도 켜져 있으므로 전용 봇 토큰과 개인 채팅 ID를 넣거나 `telegram.enabled`를 `false`로 바꾼다. 실행 스크립트는 이 파일을 셸 코드로 읽는다.
2. 계좌가 하나면 첫 기동 시 API 키로 조회한 식별자의 SHA-256 해시를 DB에 자동 등록하고 현재 매매 설정을 적용한다. 이후 기동에서 다른 계좌가 조회되면 주문 전에 종료한다. 토스 종합매매 계좌가 여러 개이면 선택할 계좌의 `accountNo`를 개행 없이 SHA-256으로 해시한 소문자 16진수를 `broker.account_key`에 넣고 다시 시작한다. 기존 스키마에 여러 계좌 이력이 있으면 `broker.account_key`로 해당 이력 중 하나를 명시한다.
3. PostgreSQL을 시작하고 `./scripts/init-db.sh`로 DB와 주문 테이블을 준비한다. DB와 로그인 역할을 처음 생성해야 한다면 같은 서버의 관리자 접속 주소를 `DB_ADMIN_URL`로 공급할 수 있다. 재실행하면 미적용 마이그레이션을 반영한다.
4. 직접 실행할 때는 프로젝트 루트에서 `./run.sh`를 실행한다. 스크립트가 `state/prod`에서 `cargo run --release --locked`로 빌드하고 기동한다. LaunchAgent로 실행 중인 계좌에는 별도 프로세스를 시작하지 않는다.

서비스 실행 중 같은 프로젝트 디렉터리의 다른 셸에서 확인한다.

```sh
./run.sh ctl status
./run.sh ctl holdings 005930
./run.sh ctl quote 005930
```

기존 `toss_prod` 스키마를 사용하던 설치는 데몬을 중지하고 같은 DB에서 `ALTER SCHEMA toss_prod RENAME TO toss;`을 실행한 뒤 새 설정으로 기동한다. 기존 `.env`의 브로커·Telegram 변수 이름은 `.env.example`과 일치시킨다.

## 주문 동작

| 입력 또는 조건 | 처리 |
| --- | --- |
| `엘지씨엔에스` 또는 종목 코드 | 실계좌가 비어 있으면 주문 가능 현금 전액을 기준으로 시장가 매수 |
| 다른 종목 보유 | 새 종목을 확인한 뒤 기존 종목을 시장가 전량 매도. 전량 체결과 빈 잔고를 확인한 뒤 새 종목을 시장가 매수 |
| 같은 종목 보유 | 보유 수량 유지 |
| `X` | 긴급 시장가 전량 매도. 진행 중인 종목 교체의 후속 매수 해제 |
| 손절·익절 조건 충족 | 브로커의 평균 매입가 대비 최근 체결가로 판정해 시장가 전량 매도 |

매수 수량은 미수 없는 원화 주문 가능 현금을 상한가와 매매 수수료율을 반영한 주당 금액으로 나눠 정수로 내린 값이다. 국내 정규장 종료 시각이 지나면 기존 주문 조건은 만료된다. 체결 뒤 현금이 남을 수 있다. 이름이 모호하거나 국내주식 여러 종목을 보유하면 교체를 보류한다.

교체 매도와 전량 매도 직전에 보유 종목 수와 수량을 다시 확인한다. 다른 종목이 추가됐거나 대상 수량이 바뀌면 매도를 중단한다. 앱에서 직접 산 수량도 포함한다.

`strategy.stop_loss_pct`와 `strategy.take_profit_pct`는 각각 양의 퍼센트이며, 한 조건을 끄려면 그 값에 `null`을 지정한다. 손절은 설정 손실률 도달 이하, 익절은 설정 수익률 도달 이상일 때 발동한다. 수수료와 세금은 판정에서 제외한다. 설정을 바꾼 뒤 `./run.sh ctl reload`로 매매 스위치, 손절·익절률과 알림 모드를 적용한다. 연결 정보 변경은 재기동이 필요하다.

## 계좌 대조와 주문 복구

`./run.sh ctl status`로 미체결·접수 미확정 건수와 최근 차단 사유를 확인한다. `./run.sh ctl reconcile`은 주문 상태와 계좌를 다시 대조한다.

| 상황 | 처리 |
| --- | --- |
| 앱에서 직접 매수·매도해 수량이 달라짐 | 해당 종목에 접수 미확정·미체결 주문이 없고 독립된 두 조회의 수량이 같으면 `account_positions.holding`을 갱신한다. `reconciliations`에 이전 수량과 조회 수량을 남긴다. |
| 증권사와 원장의 미체결 목록이 다름 | 수량만으로 보정하지 않는다. 증권사 앱의 미체결 목록과 원장 주문을 대조한다. |
| 주문 접수 여부 미확정 | 추가 매매를 보류한다. 토스증권은 고객 요청 ID로 주문을 조회할 수 없어 재기동이나 계좌 대조만으로 접수 여부를 확정할 수 없다. 주문을 재전송하지 말고 증권사 주문 내역과 원장을 먼저 확인한다. |

같은 계좌는 기존 DB와 스키마를 유지한다. 부분 체결된 자동 매도가 취소되면 확정된 잔량과 손익 조건을 다시 확인한다.

## 개발 검증

DB 스키마를 만들 수 있는 개발 계정과 폐기 가능한 PostgreSQL DB가 필요하다. 테스트는 로컬 HTTP 서버와 기록된 브로커 응답을 사용한다.

```sh
createdb -h localhost toss_test
export TOSS_INTEGRATION_DATABASE_URL='postgresql://localhost/toss_test'
cargo fmt --all -- --check
cargo clippy --all-targets --all-features --locked -- -D warnings
cargo test --all-targets --all-features --locked
cargo build --release --locked
```

## 총평가액 조회

국내 주식 평가액과 미수를 제외한 원화 매수 가능 현금이 모두 확인되면 기동 시점과 정기 보고 시점에 합계를 저장한다. 평가액 응답에서 원화 항목이 누락된 경우 보유 목록이 비었거나 모두 달러 종목임을 확인해야 국내 주식 평가액을 0원으로 처리한다. 미체결 매수 주문에 묶인 현금 등으로 인해 매수 가능 현금은 전체 예수금과 다를 수 있다. 과거에 주식 평가액만 조회한 행은 당시 값을 `equity`에 보존하고 `total_equity`는 `NULL`로 표시한다. [토스증권 API 명세](https://openapi.tossinvest.com/openapi-docs/latest/openapi.json)

```sql
SELECT DISTINCT ON (account_key) account_key,
       observed_at AT TIME ZONE 'Asia/Seoul' AS observed_at_kst, total_equity
FROM toss.account_valuations
WHERE currency = 'KRW' AND total_equity IS NOT NULL
ORDER BY account_key, observed_at DESC;
```

## 대시보드 일일 결산

`toss.daily_settlements`에서 계좌당 하루 한 행을 조회한다. `settlement_date`는 한국 날짜이며, 그날 00:00부터 다음 날 00:00 직전까지 DB에서 확인한 체결을 합산한다. 자정을 걸친 주문은 각 날짜에 확인된 금액과 수수료 증가분을 기록한다. 매수·매도 건수는 그날 체결된 고유 주문 수다.

```sql
SELECT settlement_date, account_key, currency, opening_equity, closing_equity,
       equity_change, equity_change_pct, buy_orders, sell_orders, buy_value, sell_value,
       fees, valuation_at, valuation_issue
FROM toss.daily_settlements
ORDER BY settlement_date DESC, account_key;
```

자정 첫 1분에 확인한 평가액을 마감 평가액으로 저장한다. `equity_change`와 `equity_change_pct`는 시작·마감 평가액의 차이와 증감률이다. 과거 결산과 서비스 중단 중 빠진 날짜는 보관된 장부로 복구한다. 자정 평가 기록이나 거래 금액을 확인할 수 없으면 해당 값은 `NULL`이다. 결산은 `report_checkpoints`의 `midnight_settlement` 행에 저장하며 텔레그램 발송은 기존 보고 일정을 따른다.
