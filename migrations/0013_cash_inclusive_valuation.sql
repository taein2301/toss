-- The original equity and source remain the record of what was actually reported.
ALTER TABLE account_valuations ADD COLUMN total_equity numeric GENERATED ALWAYS AS (
    CASE WHEN (currency='KRW' AND source='Toss holdings.marketValue.amount.krw + KRW buying-power.cashBuyingPower')
        OR (account_key NOT LIKE 'toss:production:%' AND source <> 'Toss holdings.marketValue.amount.krw')
        THEN equity END
) STORED;

CREATE OR REPLACE FUNCTION backfill_daily_settlements(p_account text) RETURNS void
LANGUAGE sql
BEGIN ATOMIC
    WITH first_day AS (
        SELECT (least(
            (SELECT min(confirmed_at) FROM order_fill_changes WHERE account_key=p_account),
            (SELECT min(created_at) FROM order_intents WHERE account_key=p_account),
            (SELECT min(report_day)::timestamp AT TIME ZONE 'Asia/Seoul'
             FROM report_checkpoints WHERE account_key=p_account)
        ) AT TIME ZONE 'Asia/Seoul')::date AS day
    ), missing AS (
        SELECT day + n AS settlement_date
        FROM first_day
        CROSS JOIN LATERAL generate_series(0,
            ((CURRENT_TIMESTAMP - interval '1 minute') AT TIME ZONE 'Asia/Seoul')::date - day - 1
        ) AS series(n)
        WHERE NOT EXISTS (
            SELECT FROM report_checkpoints c WHERE c.account_key=p_account
                AND c.kind='midnight_settlement' AND c.report_day=day+n
        )
    ), periods AS (
        SELECT settlement_date, settlement_date::timestamp AT TIME ZONE 'Asia/Seoul' AS starts,
            (settlement_date + 1)::timestamp AT TIME ZONE 'Asia/Seoul' AS ends
        FROM missing
    ), unit AS (
        SELECT coalesce((SELECT currency FROM account_report_currency WHERE account_key=p_account),
            CASE WHEN p_account LIKE 'toss:production:%' THEN 'KRW' END) AS currency
    )
    INSERT INTO report_checkpoints (
        account_key, kind, report_day, period_start, cutoff, currency, prior_equity, equity,
        valuation_at, valuation_issue, buy_orders, sell_orders, buy_value, sell_value, fees, attempted
    )
    SELECT p_account, 'midnight_settlement', p.settlement_date, p.starts, p.ends, u.currency,
        opening.equity, closing.equity, closing.observed_at,
        CASE WHEN closing.observed_at IS NULL THEN '자정 평가 기록 없음' END,
        t.buy_orders, t.sell_orders, t.buy_value, t.sell_value, t.fees, false
    FROM periods p CROSS JOIN unit u
    CROSS JOIN LATERAL report_fill_totals(p_account, p.starts, p.ends, u.currency, true) t
    LEFT JOIN LATERAL (
        SELECT total_equity AS equity FROM account_valuations WHERE account_key=p_account AND currency=u.currency
            AND total_equity IS NOT NULL AND observed_at >= p.starts AND observed_at < p.starts + interval '1 minute'
        ORDER BY observed_at LIMIT 1
    ) opening ON true
    LEFT JOIN LATERAL (
        SELECT total_equity AS equity, observed_at FROM account_valuations WHERE account_key=p_account AND currency=u.currency
            AND total_equity IS NOT NULL AND observed_at >= p.ends AND observed_at < p.ends + interval '1 minute'
        ORDER BY observed_at LIMIT 1
    ) closing ON true
    ON CONFLICT DO NOTHING;
END;

-- Previously published checkpoints can contain stock-only opening and closing values.
-- Look up the verified totals without rewriting those historical reports.
CREATE OR REPLACE VIEW daily_settlements AS
SELECT c.account_key, c.report_day AS settlement_date, c.period_start, c.cutoff, c.currency,
    o.total_equity AS opening_equity, v.total_equity AS closing_equity,
    v.total_equity - o.total_equity AS equity_change,
    CASE WHEN o.total_equity > 0 THEN round((v.total_equity-o.total_equity)*100/o.total_equity,2) END AS equity_change_pct,
    c.valuation_at,
    CASE WHEN c.equity IS NOT NULL AND v.total_equity IS NULL THEN '원화 매수 가능 현금 기록 없음'
         ELSE c.valuation_issue END AS valuation_issue,
    c.buy_orders, c.sell_orders, c.buy_value, c.sell_value, c.fees
FROM report_checkpoints c
LEFT JOIN account_valuations v
    ON (v.account_key,v.observed_at,v.currency)=(c.account_key,c.valuation_at,c.currency)
LEFT JOIN LATERAL (
    SELECT total_equity FROM account_valuations
    WHERE account_key=c.account_key AND currency=c.currency AND total_equity IS NOT NULL
      AND observed_at >= c.period_start AND observed_at < c.period_start + interval '1 minute'
    ORDER BY observed_at LIMIT 1
) o ON true
WHERE c.kind='midnight_settlement';
