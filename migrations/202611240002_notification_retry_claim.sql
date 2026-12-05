ALTER TABLE notification_deliveries ADD COLUMN retry_claim_token TEXT;
ALTER TABLE notification_deliveries ADD COLUMN retry_claim_until INTEGER;
