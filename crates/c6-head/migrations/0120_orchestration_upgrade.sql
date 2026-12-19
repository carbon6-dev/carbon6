-- Include the pre-conversion database in the normal upgrade backup. The head
-- retires the old tables only after all skill versions have been written.
INSERT OR IGNORE INTO settings(key,value) VALUES ('orchestration_upgrade','false');
