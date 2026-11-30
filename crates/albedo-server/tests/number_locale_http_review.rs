//! T-0093: number locale formatting through the real build and Tier-B HTTP path.

#![cfg(feature = "forge")]

#[path = "support/live_app.rs"]
mod live_app;

use live_app::{build_app, client, start};

const CONFIG: &str = r#"
export default {
  contract_version: 1,
  root: "src",
  entry: "routes/index.tsx",
  server: { host: "127.0.0.1", port: 3000 },
  forge: {
    guestbook: { fields: { author: "text", message: "text" } },
    offers: {
      fields: { amount: "int" },
      edit: "anyone",
      seed: [{ amount: 1234567 }],
    },
  },
};
"#;

const PAGE: &str = r#"
import { useSharedSlot } from "albedo";
import { offers } from "albedo/forge";

export default function LocalePage() {
  const rows = useSharedSlot(offers);
  return (
    <ul>
      {rows.map((row) => (
        <li key={row.id}>{
          row.amount.toLocaleString("en-IN") + "|" +
          row.amount.toLocaleString("en-US") + "|" +
          row.amount.toLocaleString() + "|" +
          ((row.amount - 67) / 1000).toLocaleString("en-IN", { maximumFractionDigits: 2 }) + "|" +
          typeof Intl
        }</li>
      ))}
    </ul>
  );
}
"#;

#[tokio::test]
async fn tier_b_http_renders_indian_and_default_grouping_without_defining_intl() {
    let app = build_app(CONFIG, &[("routes/locale.tsx", PAGE)]);
    let (_server, base) = start(&app).await;
    let client = client();
    for pass in 0..2 {
        let response = client
            .get(format!("{base}/locale"))
            .send()
            .await
            .expect("page request");
        assert!(response.status().is_success(), "{}", response.status());
        let html = response.text().await.expect("page HTML");
        assert!(
            html.contains("12,34,567|1,234,567|1,234,567|1,234.5|undefined"),
            "pass {pass}: {html}"
        );
    }
}
