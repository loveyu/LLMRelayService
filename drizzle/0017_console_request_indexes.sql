DROP INDEX "idx_model_aliases_alias";--> statement-breakpoint
CREATE INDEX "idx_console_requests_api_key_name" ON "console_requests" USING btree ("api_key_name","created_at");--> statement-breakpoint
CREATE INDEX "idx_console_requests_response_status" ON "console_requests" USING btree ("response_status","created_at");--> statement-breakpoint
CREATE INDEX "idx_console_requests_total_tokens" ON "console_requests" USING btree ("total_tokens");