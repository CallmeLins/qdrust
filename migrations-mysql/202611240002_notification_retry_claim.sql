ALTER TABLE notification_deliveries ADD COLUMN retry_claim_token VARCHAR(64);
ALTER TABLE notification_deliveries ADD COLUMN retry_claim_until BIGINT;
