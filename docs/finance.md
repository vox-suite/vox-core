# Fold and Finance

Fold reads INR transactions through its hosted MCP service. Finance owns the transaction records in Vox's existing Database module. The optional Finance → Timeline link exports a timestamp and a generic direction. Agent access is off. Application-level encryption covers the OAuth credentials and pending verifier. Transaction records use the same scoped database storage as other Vox data.

## Enable a test connection

1. Apply the Core migrations, including `20261217000000_fold.sql`. Set `FOLD_REDIRECT_URI` to the public HTTPS origin of the connector API followed by `/v1/connectors/fold/callback`. For Oracle releases this is a GitHub environment variable. Restart Core. Without it Fold sync stays disabled.
2. Install the matching Desktop build. In Fold link a supported bank, enable MCP under Profile and check subscription eligibility. Gmail access is unnecessary for bank imports.
3. In Vox Connections add Fold from App connectors and choose Connect Fold. Complete the phone verification in Fold's browser page. Vox uses dynamic client registration, PKCE and the read and offline access scopes. The only data tool it calls is `list_transactions`.
4. Check the first sync and repeat Sync now. A replay with unchanged data should report zero changes. Scheduled sync runs every six hours, with an hourly retry after failure. The bank may refresh less frequently.
5. In Finance → Context add the Timeline subscription to share transaction direction and time. Check the number of entries against Fold. Removing the link hides projected events. Disconnect in the Fold panel to remove Vox's credentials and stop imports. Also revoke Vox in Fold. Existing Finance records remain.

## Verification boundary

Fold sends the timestamp in `date` and the optional merchant in `merchant_name`. Use the first page’s `total_matched` to verify completeness because subsequent cursor pages can report zero. Reject duplicate IDs or inconsistent counts before writing to Finance. The current decoder accepts structured JSON or one JSON text block. It expects stable transaction IDs, INR in rupees with up to two decimal places, debit or credit direction and timestamps with explicit offsets. If the tool declares both date filters the importer requests the previous 30 days plus today. Otherwise Fold's default window applies. This is not a full historical archive. Missing records do not trigger deletions.

Finance keys each row by the Fold transaction ID within the Vox tenant. A repeat updates the same record. Equal purchases with different IDs remain separate. The Gmail connector still reads message metadata only. It does not generate financial events. Before adding Gmail as an independent source, introduce an evidence record keyed by message ID, match confirmed transactions by an issuer reference and instrument, and leave ambiguous matches unposted. Do not merge by amount and date alone.
