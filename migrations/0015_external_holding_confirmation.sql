ALTER TABLE account_positions ADD COLUMN external_candidate_holding NUMERIC;

CREATE OR REPLACE FUNCTION advance_position_revision() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    NEW.revision := OLD.revision + 1;
    NEW.zero_candidate_at := NULL;
    NEW.zero_candidate_revision := NULL;
    NEW.external_candidate_holding := NULL;
    RETURN NEW;
END;
$$;

CREATE OR REPLACE FUNCTION invalidate_zero_candidate() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    -- Serialize acceptance with a reconciliation that may be setting a candidate.
    UPDATE account_positions p SET zero_candidate_at=NULL, zero_candidate_revision=NULL,
        external_candidate_holding=NULL
    FROM order_intents i WHERE (i.account_key,i.client_order_id)=(NEW.account_key,NEW.client_order_id)
      AND (p.account_key,p.symbol)=(i.account_key,i.symbol);
    RETURN NEW;
END;
$$;
