//! regression extras core: CRM ledger, plugin catalog, computer-use driver
//! gate, remote pairing, voice engine detection. Everything local-first:
//! no cloud account, no stored secrets, external engines are user
//! commands detected on PATH, never bundled or faked.

use crate::store::{now_ms, write_atomic, write_atomic_private, FileLock, Store};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::PathBuf;

// ---------- CRM ledger (customers / plans / payments / activity) ----------

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Default)]
pub struct CrmEvent {
    pub kind: String, // customer | payment | activity
    pub name: String,
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub plan: String,
    #[serde(default)]
    pub amount_cents: i64,
    #[serde(default)]
    pub note: String,
    pub ts_ms: u128,
}

fn crm_append(store: &Store, ev: &CrmEvent) -> std::io::Result<()> {
    // Locked + torn-line guard + fsync, same discipline as the
    // mailbox log: concurrent GUI/CLI appends must not interleave
    // into unparseable lines and silently lose payments.
    let _lock = FileLock::acquire(&store.root.join("crm.lock"))?;
    let path = store.root.join("crm.jsonl");
    let mut f = crate::store::open_append_guarded(&path)?;
    crate::store::truncate_torn_tail(&mut f)?;
    writeln!(f, "{}", serde_json::to_string(ev).unwrap())?;
    f.sync_data()
}

pub fn crm_events(store: &Store) -> Vec<CrmEvent> {
    // Lossy per line: one bad byte must not empty the whole ledger.
    crate::store::read_file_guarded(&store.root.join("crm.jsonl"), 64 * 1024 * 1024)
        .map(|bytes| bytes.split(|b| *b == b'\n')
            .filter_map(|l| serde_json::from_str(&String::from_utf8_lossy(l)).ok())
            .collect())
        .unwrap_or_default()
}

pub fn crm_add_customer(store: &Store, name: &str, email: &str, plan: &str) -> std::io::Result<CrmEvent> {
    if name.trim().is_empty() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "customer name is empty"));
    }
    let ev = CrmEvent { kind: "customer".into(), name: name.trim().into(), email: email.trim().into(), plan: plan.trim().into(), ts_ms: now_ms(), ..Default::default() };
    crm_append(store, &ev)?;
    Ok(ev)
}

pub fn crm_record_payment(store: &Store, name: &str, amount_cents: i64, note: &str) -> std::io::Result<CrmEvent> {
    if name.trim().is_empty() || amount_cents <= 0 {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "payment needs a name and a positive amount"));
    }
    let ev = CrmEvent { kind: "payment".into(), name: name.trim().into(), amount_cents, note: note.into(), ts_ms: now_ms(), ..Default::default() };
    crm_append(store, &ev)?;
    Ok(ev)
}

pub fn crm_activity(store: &Store, name: &str, note: &str) -> std::io::Result<CrmEvent> {
    if name.trim().is_empty() || note.trim().is_empty() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "activity needs a name and a note"));
    }
    let ev = CrmEvent { kind: "activity".into(), name: name.trim().into(), note: note.into(), ts_ms: now_ms(), ..Default::default() };
    crm_append(store, &ev)?;
    Ok(ev)
}

/// (name, email, plan, total_paid_cents) per known customer, payments
/// from unknown names still counted under their name.
pub fn crm_customers(store: &Store) -> Vec<(String, String, String, i64)> {
    let mut out: Vec<(String, String, String, i64)> = Vec::new();
    for ev in crm_events(store) {
        let row = match out.iter_mut().find(|r| r.0.eq_ignore_ascii_case(&ev.name)) {
            Some(r) => r,
            None => { out.push((ev.name.clone(), String::new(), String::new(), 0)); out.last_mut().unwrap() }
        };
        match ev.kind.as_str() {
            // Re-adding a customer with blank fields updates only
            // what was given; it must not erase a known email/plan.
            "customer" => {
                if !ev.email.trim().is_empty() { row.1 = ev.email.clone(); }
                if !ev.plan.trim().is_empty() { row.2 = ev.plan.clone(); }
            }
            // Saturating: a corrupt/huge ledger must not overflow-panic.
            "payment" => row.3 = row.3.saturating_add(ev.amount_cents),
            _ => {}
        }
    }
    out
}

// ---------- plugin catalog (own seed list, install = write manifest) ----------

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct CatalogEntry {
    pub slug: String,
    pub name: String,
    pub description: String,
    pub category: String,
    pub command: String,
    pub args: Vec<String>,
    pub keywords: Vec<String>,
    /// Env var the user must set themselves; the app never stores it.
    pub needs_env: String,
    /// Package confirmed present on its registry (checked 2027-01-01).
    pub verified: bool,
}

/// Packages confirmed on npm registry 2027-01-01 with a latest
/// version that declares a bin (npx can actually run it). Entries
/// whose package did not exist or had no bin were replaced with a
/// verified package or removed in regression; none are templates.
const VERIFIED_PACKAGES: &[&str] = &["@activecampaign/postmark-mcp","@adyen/mcp","@anaisbetts/mcp-youtube","@ansible/ansible-mcp-server","@aparkerio/pagerduty-mcp-server","@apify/actors-mcp-server","@azure/mcp","@backblaze-labs/b2-mcp","@betterhunt/render-mcp-server","@browsermcp/mcp","@circleci/mcp-server-circleci","@cloudflare/mcp-server-cloudflare","@contentful/mcp-server","@couchbasedatabase/couchbase-mcp","@digitalocean/mcp","@elastic/mcp-server-elasticsearch","@heroku/mcp-server","@jddoesdev/spotify-mcp-server","@joselmg/mailchimp-mcp-server","@k-jarzyna/mcp-miro","@luminarylane/sanity-mcp-server","@mailgun/mcp-server","@modelcontextprotocol/server-aws-kb-retrieval","@modelcontextprotocol/server-brave-search","@modelcontextprotocol/server-everything","@modelcontextprotocol/server-filesystem","@modelcontextprotocol/server-gdrive","@modelcontextprotocol/server-github","@modelcontextprotocol/server-gitlab","@modelcontextprotocol/server-google-maps","@modelcontextprotocol/server-memory","@modelcontextprotocol/server-postgres","@modelcontextprotocol/server-puppeteer","@modelcontextprotocol/server-redis","@modelcontextprotocol/server-sequential-thinking","@modelcontextprotocol/server-slack","@mrfentmen/beehiiv-mcp","@mtane0412/ghost-mcp-server","@nasseratic/monday-mcp-server","@netlify/mcp","@notionhq/notion-mcp-server","@paddle/paddle-mcp","@pinecone-database/mcp","@playwright/mcp","@pullapi/coinmarketcap-scraper-mcp","@serverless-dna/mkdocs-mcp","@shortcut/mcp","@stripe/mcp","@supabase/mcp-server-supabase","@takashito/linode-mcp-server","@upstash/context7-mcp","@upstash/mcp-server","@zeplin/mcp-server","@zxkane/quip-mcp-server","ainative-strapi-mcp-server","airtable-mcp-server","alpha-vantage-mcp-server","appwrite-mcp-server","arxiv-mcp-server","atlassian-mcp-server","aws-dynamodb-mcp-server","basecamp-mcp","bear-mcp-server","bigquery-mcp-server","bitbucket-mcp-server","box-mcp-server","chrome-devtools-mcp","clickhouse-mcp-server","clickup-mcp-server","cloudinary-mcp-server","coda-mcp-server","codecov-mcp-server","confluence-mcp-server","crisp-mcp-server","datadog-mcp-server","deepsource-mcp-server","directus-mcp-server","discord-readonly-mcp","docker-mcp","drawio-mcp-server","dropbox-mcp-server","drtrips-openweather-mcp-server","duckdb-mcp","dynamic-pocketbase-mcp","elevenlabs-mcp-enhanced","evernote-mcp-server","exa-mcp-server","excalidraw-mcp-server","figma-comments-mcp-server","figma-mcp-server","firebase-mcp","firecrawl-mcp","freshdesk-mcp","front-mcp-server","gcp-mcp-server","gemini-mcp-server","gmail-mcp-server","google-calendar-mcp","gorgias-mcp-server","grafana-mcp","gumroad-mcp","hetzner-mcp-server","hubspot-mcp","huggingface-mcp-server","influxdb-mcp-server","jenkins-mcp-server","jira-mcp-server","joplin-mcp-server","kafka-mcp-server","kubernetes-mcp-server","lemonsqueezy-mcp-server","linear-mcp-server","linkedin-mcp-server","logseq-mcp-server","make-mcp-server","mariadb-mcp-server","mcp-asana-minimal","mcp-cassandra-server-uvipatil","mcp-google-sheets-full","mcp-telegram","mcpfirestoredb","mercury-mcp-server","minio-mcp-server","mongodb-mcp-server","ms-onedrive-mcp","mssql-mcp-server","mysql-mcp-server","n8n-mcp-server","neo4j-mcpserver","newrelic-mcp","nextcloud-mcp-server","obsidian-mcp-server","ollama-mcp-server","openai-mcp-server","openrouter-mcp-server","outlook-mcp-server","penpot-mcp-server","qdrant-mcp-server","quickbooks-mcp","rabbitmq-mcp","railway-mcp-server","reddit-mcp-server","replicate-mcp-server","resend-mcp-server","roam-research-mcp","s3-mcp-server","salesforce-mcp-server","sendgrid-mcp-server","sharepoint-mcp-server","shopify-mcp-server","signal-mcp-server","sketch-mcp-server","snowflake-mcp-server","sonarqube-mcp-server","splunk-mcp-server","square-mcp-server","substack-mcp-plus","tavily-mcp","teams-mcp-server","terraform-mcp-server","todoist-mcp-server","trello-mcp-server","twilio-mcp-server","twitter-mcp-server","vercel-mcp","webflow-mcp-server","whatsapp-mcp-server","wikipedia-mcp-server","wise-mcp-server","wordpress-mcp-server","xero-mcp","zendesk-mcp-server","zoom-mcp-server","@codespar/mcp-braintree","mcp-brex","buttondown-mcp","@codespar/mcp-chargebee","@techlibs/codesandbox-mcp","convertkit-mcp","customerio-mcp","@imenam/mcp-dependabot-tracker","fly-io-mcp-server","framer-mcp-bridge","gitbook-mcp","@davidianstyle/google-mcp","@mrfentmen/groq-mcp","guru-mcp","erica-helpscout-mcp","@jmrgrav/mcp-hugo-server-go","jekyll-component-mcp","missive-mcp","mistral-mcp","@robinson_ai_systems/neon-mcp","owncloud-mcp","@imazhar101/mcp-paypal-server","recurly-mcp","seafile-mcp","@russwyte/slabby","@iflow-mcp/smartsheet-server","stackblitz-mcp","standardnotes-mcp","codex-tldraw-mcp","together-mcp","mcp-turso","@wasabis3/mcp"];
/// PyPI packages run via uvx, not npm (verified present on PyPI 2027-01-01).
const PYPI_PACKAGES: &[(&str,&str)] = &[("fetch","mcp-server-fetch"),("git","mcp-server-git"),("sqlite","mcp-server-sqlite"),("time","mcp-server-time"),("sentry","mcp-server-sentry"),("activecampaign","mcp-activecampaign"),("canva","canva-mcp"),("chroma","chroma-mcp-server"),("couchdb","couchdb-mcp-server"),("docusaurus","docusaurus-mcp"),("dropbox-paper","dropbox-paper-mcp"),("hackernews","hackernews-mcp"),("intercom","mcp-intercom"),("klaviyo","klaviyo-mcp-server"),("matrix","mcp-server-matrix"),("oracle-db","oracle-db-mcp"),("timescaledb","timescaledb-mcp"),("vultr","mcp-vultr"),("weaviate","weaviate-mcp")];

fn entry(slug: &str, desc: &str, cat: &str, args: &[&str], kw: &[&str], env: &str) -> CatalogEntry {
    let pkg = args.get(1).copied().unwrap_or("");
    if let Some((_, py)) = PYPI_PACKAGES.iter().find(|(s, _)| *s == slug) {
        let mut a = vec![py.to_string()];
        a.extend(args.iter().skip(2).map(|s| s.to_string()));
        return CatalogEntry {
            slug: slug.into(), name: slug.into(), description: desc.into(), category: cat.into(),
            command: "uvx".into(), args: a,
            keywords: kw.iter().map(|s| s.to_string()).collect(), needs_env: env.into(),
            verified: true,
        };
    }
    CatalogEntry {
        slug: slug.into(), name: slug.into(), description: desc.into(), category: cat.into(),
        command: "npx".into(), args: args.iter().map(|s| s.to_string()).collect(),
        keywords: kw.iter().map(|s| s.to_string()).collect(), needs_env: env.into(),
        verified: VERIFIED_PACKAGES.contains(&pkg),
    }
}

/// Built-in seed catalog written for this app. Installing only writes a
/// manifest into plugins/; nothing downloads until the user runs a turn
/// that calls it (npx fetches on first run, stated in the CLI output).
/// Cached: the GUI asks every frame, rebuilding 224 entries each time
/// was wasted allocation.
pub fn catalog() -> Vec<CatalogEntry> {
    catalog_cached().to_vec()
}
/// Borrowed catalog: GUI renders it every frame, cloning 224
/// entries per frame was pure waste (regression audit).
pub fn catalog_cached() -> &'static [CatalogEntry] {
    static CACHE: std::sync::OnceLock<Vec<CatalogEntry>> = std::sync::OnceLock::new();
    CACHE.get_or_init(build_catalog)
}
fn build_catalog() -> Vec<CatalogEntry> {
    vec![
        entry("filesystem", "Read and write files in folders you allow", "files", &["-y", "@modelcontextprotocol/server-filesystem", "."], &["file", "folder", "read", "write"], ""),
        entry("fetch", "Fetch a web page as markdown", "web", &["-y", "@modelcontextprotocol/server-fetch"], &["fetch", "url", "web", "page"], ""),
        entry("git", "Inspect a local git repository", "code", &["-y", "@modelcontextprotocol/server-git"], &["git", "commit", "repo", "diff"], ""),
        entry("sqlite", "Query a local SQLite database", "data", &["-y", "@modelcontextprotocol/server-sqlite", "--db-path", "data.db"], &["sql", "sqlite", "database", "query"], ""),
        entry("memory", "Knowledge-graph memory across chats", "memory", &["-y", "@modelcontextprotocol/server-memory"], &["remember", "memory", "recall"], ""),
        entry("time", "Current time and timezone conversion", "utility", &["-y", "@modelcontextprotocol/server-time"], &["time", "timezone", "clock"], ""),
        entry("github", "GitHub issues and pull requests", "code", &["-y", "@modelcontextprotocol/server-github"], &["github", "issue", "pull"], "GITHUB_TOKEN"),
        entry("postgres", "Read-only Postgres queries", "data", &["-y", "@modelcontextprotocol/server-postgres"], &["postgres", "pg", "sql"], "DATABASE_URL"),
        entry("brave-search", "Web search via Brave", "web", &["-y", "@modelcontextprotocol/server-brave-search"], &["search", "brave", "web"], "BRAVE_API_KEY"),
        entry("slack", "Slack channels and messages", "messaging", &["-y", "@modelcontextprotocol/server-slack"], &["slack", "channel", "message"], "SLACK_BOT_TOKEN"),
        entry("google-drive", "Google Drive files", "files", &["-y", "@modelcontextprotocol/server-gdrive"], &["drive", "google", "docs"], "GDRIVE_CREDENTIALS_PATH"),
        entry("google-maps", "Places, directions, geocoding", "web", &["-y", "@modelcontextprotocol/server-google-maps"], &["maps", "place", "directions"], "GOOGLE_MAPS_API_KEY"),
        entry("puppeteer", "Browser automation and screenshots", "web", &["-y", "@modelcontextprotocol/server-puppeteer"], &["browser", "screenshot", "click"], ""),
        entry("redis", "Redis key-value store", "data", &["-y", "@modelcontextprotocol/server-redis"], &["redis", "cache", "key"], "REDIS_URL"),
        entry("sentry", "Sentry issues and errors", "code", &["-y", "@modelcontextprotocol/server-sentry"], &["sentry", "error", "issue"], "SENTRY_AUTH_TOKEN"),
        entry("notion", "Notion pages and databases", "docs", &["-y", "@notionhq/notion-mcp-server"], &["notion", "page", "database"], "NOTION_TOKEN"),
        entry("playwright", "Playwright browser automation", "web", &["-y", "@playwright/mcp"], &["playwright", "browser", "test"], ""),
        entry("supabase", "Supabase database and auth", "data", &["-y", "@supabase/mcp-server-supabase"], &["supabase", "postgres", "auth"], "SUPABASE_ACCESS_TOKEN"),
        entry("stripe", "Stripe payments and customers", "payments", &["-y", "@stripe/mcp"], &["stripe", "payment", "customer"], "STRIPE_SECRET_KEY"),
        entry("linear", "Linear issues and projects", "code", &["-y", "linear-mcp-server"], &["linear", "issue", "project"], "LINEAR_API_KEY"),
        entry("mongodb", "MongoDB collections and queries", "data", &["-y", "mongodb-mcp-server"], &["mongo", "mongodb", "collection"], "MDB_MCP_CONNECTION_STRING"),
        entry("docker", "Docker containers and images", "code", &["-y", "docker-mcp"], &["docker", "container", "image"], ""),
        entry("kubernetes", "Kubernetes clusters and pods", "code", &["-y", "kubernetes-mcp-server"], &["kubernetes", "k8s", "pod"], "KUBECONFIG"),
        entry("youtube", "YouTube transcripts and metadata", "web", &["-y", "@anaisbetts/mcp-youtube"], &["youtube", "video", "transcript"], ""),
        entry("everything", "Reference test server with every feature", "utility", &["-y", "@modelcontextprotocol/server-everything"], &["test", "everything", "demo"], ""),
        entry("sequential-thinking", "Step-by-step reasoning scratchpad", "utility", &["-y", "@modelcontextprotocol/server-sequential-thinking"], &["think", "reason", "plan"], ""),
        entry("gitlab", "GitLab projects and merge requests", "code", &["-y", "@modelcontextprotocol/server-gitlab"], &["gitlab", "merge", "repo"], "GITLAB_PERSONAL_ACCESS_TOKEN"),
        entry("aws-kb", "Retrieve from an AWS knowledge base", "data", &["-y", "@modelcontextprotocol/server-aws-kb-retrieval"], &["aws", "knowledge", "bedrock"], "AWS_ACCESS_KEY_ID,AWS_SECRET_ACCESS_KEY"),
        entry("context7", "Up-to-date library documentation", "code", &["-y", "@upstash/context7-mcp"], &["docs", "library", "context7"], ""),
        entry("exa", "Exa web search and research", "web", &["-y", "exa-mcp-server"], &["exa", "search", "research"], "EXA_API_KEY"),
        entry("tavily", "Tavily web search and extract", "web", &["-y", "tavily-mcp"], &["tavily", "search", "extract"], "TAVILY_API_KEY"),
        entry("firecrawl", "Firecrawl scrape and crawl", "web", &["-y", "firecrawl-mcp"], &["firecrawl", "scrape", "crawl"], "FIRECRAWL_API_KEY"),
        entry("apify", "Apify actors as tools", "web", &["-y", "@apify/actors-mcp-server"], &["apify", "actor", "scrape"], "APIFY_TOKEN"),
        entry("browsermcp", "Control your own Chrome tab", "web", &["-y", "@browsermcp/mcp"], &["browser", "chrome", "tab"], ""),
        entry("chrome-devtools", "Chrome DevTools inspection", "web", &["-y", "chrome-devtools-mcp"], &["chrome", "devtools", "inspect"], ""),
        entry("airtable", "Airtable bases and records", "data", &["-y", "airtable-mcp-server"], &["airtable", "base", "record"], "AIRTABLE_API_KEY"),
        entry("netlify", "Netlify sites and deploys", "code", &["-y", "@netlify/mcp"], &["netlify", "deploy", "site"], "NETLIFY_AUTH_TOKEN"),
        entry("cloudflare", "Cloudflare workers and zones", "code", &["-y", "@cloudflare/mcp-server-cloudflare"], &["cloudflare", "worker", "dns"], "CLOUDFLARE_API_TOKEN"),
        entry("vercel", "Vercel projects and deployments", "code", &["-y", "vercel-mcp"], &["vercel", "deploy", "project"], "VERCEL_TOKEN"),
        entry("firebase", "Firebase projects and data", "data", &["-y", "firebase-mcp"], &["firebase", "firestore", "auth"], "FIREBASE_TOKEN"),
        entry("elasticsearch", "Elasticsearch indices and search", "data", &["-y", "@elastic/mcp-server-elasticsearch"], &["elastic", "elasticsearch", "index"], "ES_URL"),
        entry("mysql", "MySQL queries", "data", &["-y", "mysql-mcp-server"], &["mysql", "sql", "database"], "MYSQL_CONNECTION_STRING"),
        entry("snowflake", "Snowflake warehouse queries", "data", &["-y", "snowflake-mcp-server"], &["snowflake", "warehouse", "sql"], "SNOWFLAKE_ACCOUNT"),
        entry("bigquery", "BigQuery datasets and jobs", "data", &["-y", "bigquery-mcp-server"], &["bigquery", "gcp", "sql"], "GOOGLE_APPLICATION_CREDENTIALS"),
        entry("grafana", "Grafana dashboards and alerts", "utility", &["-y", "grafana-mcp"], &["grafana", "dashboard", "alert"], "GRAFANA_API_KEY"),
        entry("jira", "Jira issues and boards", "code", &["-y", "jira-mcp-server"], &["jira", "issue", "board"], "JIRA_API_TOKEN"),
        entry("confluence", "Confluence pages and search", "docs", &["-y", "confluence-mcp-server"], &["confluence", "page", "wiki"], "CONFLUENCE_API_TOKEN"),
        entry("figma", "Figma files and components", "design", &["-y", "figma-mcp-server"], &["figma", "design", "component"], "FIGMA_ACCESS_TOKEN"),
        entry("discord", "Discord servers and messages", "messaging", &["-y", "discord-readonly-mcp"], &["discord", "server", "message"], "DISCORD_TOKEN"),
        entry("telegram", "Telegram chats and messages", "messaging", &["-y", "mcp-telegram"], &["telegram", "chat", "message"], "TELEGRAM_BOT_TOKEN"),
        entry("whatsapp", "WhatsApp messages", "messaging", &["-y", "whatsapp-mcp-server"], &["whatsapp", "chat", "message"], "WHATSAPP_TOKEN"),
        entry("gmail", "Gmail search and send", "messaging", &["-y", "gmail-mcp-server"], &["gmail", "email", "mail"], "GMAIL_CREDENTIALS_PATH"),
        entry("google-calendar", "Google Calendar events", "utility", &["-y", "google-calendar-mcp"], &["calendar", "event", "schedule"], "GOOGLE_CREDENTIALS_PATH"),
        entry("todoist", "Todoist tasks and projects", "utility", &["-y", "todoist-mcp-server"], &["todoist", "task", "project"], "TODOIST_API_TOKEN"),
        entry("obsidian", "Obsidian vault notes", "docs", &["-y", "obsidian-mcp-server"], &["obsidian", "vault", "note"], "OBSIDIAN_API_KEY"),
        entry("huggingface", "Hugging Face models and datasets", "data", &["-y", "huggingface-mcp-server"], &["huggingface", "model", "dataset"], "HF_TOKEN"),
        entry("replicate", "Replicate model runs", "data", &["-y", "replicate-mcp-server"], &["replicate", "model", "image"], "REPLICATE_API_TOKEN"),
        entry("elevenlabs", "ElevenLabs speech synthesis", "utility", &["-y", "elevenlabs-mcp-enhanced"], &["elevenlabs", "speech", "voice"], "ELEVENLABS_API_KEY"),
        entry("spotify", "Spotify playback and playlists", "utility", &["-y", "@jddoesdev/spotify-mcp-server"], &["spotify", "music", "playlist"], "SPOTIFY_CLIENT_ID,SPOTIFY_CLIENT_SECRET"),
        entry("shopify", "Shopify store and products", "payments", &["-y", "shopify-mcp-server"], &["shopify", "store", "product"], "SHOPIFY_ACCESS_TOKEN"),
        entry("wordpress", "WordPress posts and media", "docs", &["-y", "wordpress-mcp-server"], &["wordpress", "post", "blog"], "WORDPRESS_APP_PASSWORD"),
        entry("webflow", "Webflow sites and CMS", "design", &["-y", "webflow-mcp-server"], &["webflow", "site", "cms"], "WEBFLOW_API_TOKEN"),
        entry("canva", "Canva designs", "design", &["-y", "canva-mcp-server"], &["canva", "design", "graphic"], "CANVA_ACCESS_TOKEN"),
        entry("asana", "Asana tasks and projects", "utility", &["-y", "mcp-asana-minimal"], &["asana", "task", "project"], "ASANA_ACCESS_TOKEN"),
        entry("monday", "Monday boards and items", "utility", &["-y", "@nasseratic/monday-mcp-server"], &["monday", "board", "item"], "MONDAY_API_TOKEN"),
        entry("clickup", "ClickUp tasks and spaces", "utility", &["-y", "clickup-mcp-server"], &["clickup", "task", "space"], "CLICKUP_API_TOKEN"),
        entry("trello", "Trello boards and cards", "utility", &["-y", "trello-mcp-server"], &["trello", "board", "card"], "TRELLO_API_KEY"),
        entry("miro", "Miro boards and diagrams", "design", &["-y", "@k-jarzyna/mcp-miro"], &["miro", "board", "diagram"], "MIRO_ACCESS_TOKEN"),
        entry("make", "Make scenarios and modules", "utility", &["-y", "make-mcp-server"], &["make", "automation", "scenario"], "MAKE_API_KEY"),
        entry("n8n", "n8n workflows and executions", "utility", &["-y", "n8n-mcp-server"], &["n8n", "workflow", "automation"], "N8N_API_KEY"),
        entry("hubspot", "HubSpot contacts and deals", "payments", &["-y", "hubspot-mcp"], &["hubspot", "crm", "deal"], "HUBSPOT_ACCESS_TOKEN"),
        entry("salesforce", "Salesforce records and queries", "data", &["-y", "salesforce-mcp-server"], &["salesforce", "crm", "record"], "SALESFORCE_ACCESS_TOKEN"),
        entry("zendesk", "Zendesk tickets and users", "messaging", &["-y", "zendesk-mcp-server"], &["zendesk", "ticket", "support"], "ZENDESK_API_TOKEN"),
        entry("intercom", "Intercom conversations", "messaging", &["-y", "intercom-mcp-server"], &["intercom", "chat", "support"], "INTERCOM_ACCESS_TOKEN"),
        entry("mailchimp", "Mailchimp lists and campaigns", "messaging", &["-y", "@joselmg/mailchimp-mcp-server"], &["mailchimp", "email", "campaign"], "MAILCHIMP_API_KEY"),
        entry("sendgrid", "SendGrid mail and stats", "messaging", &["-y", "sendgrid-mcp-server"], &["sendgrid", "email", "mail"], "SENDGRID_API_KEY"),
        entry("twilio", "Twilio SMS and calls", "messaging", &["-y", "twilio-mcp-server"], &["twilio", "sms", "call"], "TWILIO_AUTH_TOKEN"),
        entry("zoom", "Zoom meetings and recordings", "messaging", &["-y", "zoom-mcp-server"], &["zoom", "meeting", "video"], "ZOOM_ACCESS_TOKEN"),
        entry("dropbox", "Dropbox files and folders", "files", &["-y", "dropbox-mcp-server"], &["dropbox", "file", "folder"], "DROPBOX_ACCESS_TOKEN"),
        entry("box", "Box files and folders", "files", &["-y", "box-mcp-server"], &["box", "file", "folder"], "BOX_ACCESS_TOKEN"),
        entry("onedrive", "OneDrive files", "files", &["-y", "ms-onedrive-mcp"], &["onedrive", "file", "microsoft"], "ONEDRIVE_ACCESS_TOKEN"),
        entry("s3", "Amazon S3 buckets and objects", "files", &["-y", "s3-mcp-server"], &["s3", "aws", "bucket"], "AWS_ACCESS_KEY_ID,AWS_SECRET_ACCESS_KEY"),
        entry("azure", "Azure resources", "code", &["-y", "@azure/mcp"], &["azure", "microsoft", "cloud"], "AZURE_SUBSCRIPTION_ID"),
        entry("gcp", "Google Cloud resources", "code", &["-y", "gcp-mcp-server"], &["gcp", "google", "cloud"], "GOOGLE_APPLICATION_CREDENTIALS"),
        entry("terraform", "Terraform plans and state", "code", &["-y", "terraform-mcp-server"], &["terraform", "infra", "plan"], ""),
        entry("ansible", "Ansible playbooks and hosts", "code", &["-y", "@ansible/ansible-mcp-server"], &["ansible", "playbook", "host"], ""),
        entry("jenkins", "Jenkins jobs and builds", "code", &["-y", "jenkins-mcp-server"], &["jenkins", "build", "job"], "JENKINS_API_TOKEN"),
        entry("circleci", "CircleCI pipelines", "code", &["-y", "@circleci/mcp-server-circleci"], &["circleci", "pipeline", "build"], "CIRCLECI_TOKEN"),
        entry("bitbucket", "Bitbucket repos and pull requests", "code", &["-y", "bitbucket-mcp-server"], &["bitbucket", "repo", "pull"], "BITBUCKET_TOKEN"),
        entry("sonarqube", "SonarQube quality and issues", "code", &["-y", "sonarqube-mcp-server"], &["sonar", "quality", "issue"], "SONAR_TOKEN"),
        entry("datadog", "Datadog metrics and monitors", "utility", &["-y", "datadog-mcp-server"], &["datadog", "metric", "monitor"], "DD_API_KEY"),
        entry("newrelic", "New Relic metrics and alerts", "utility", &["-y", "newrelic-mcp"], &["newrelic", "metric", "alert"], "NEW_RELIC_API_KEY"),
        entry("pagerduty", "PagerDuty incidents", "utility", &["-y", "@aparkerio/pagerduty-mcp-server"], &["pagerduty", "incident", "alert"], "PAGERDUTY_API_TOKEN"),
        entry("splunk", "Splunk searches and logs", "data", &["-y", "splunk-mcp-server"], &["splunk", "log", "search"], "SPLUNK_TOKEN"),
        entry("kafka", "Kafka topics and messages", "data", &["-y", "kafka-mcp-server"], &["kafka", "topic", "stream"], "KAFKA_BROKERS"),
        entry("rabbitmq", "RabbitMQ queues", "data", &["-y", "rabbitmq-mcp"], &["rabbitmq", "queue", "message"], "RABBITMQ_URL"),
        entry("pinecone", "Pinecone vector indexes", "data", &["-y", "@pinecone-database/mcp"], &["pinecone", "vector", "embedding"], "PINECONE_API_KEY"),
        entry("weaviate", "Weaviate vector search", "data", &["-y", "weaviate-mcp-server"], &["weaviate", "vector", "search"], "WEAVIATE_API_KEY"),
        entry("qdrant", "Qdrant vector collections", "data", &["-y", "qdrant-mcp-server"], &["qdrant", "vector", "collection"], "QDRANT_API_KEY"),
        entry("chroma", "Chroma vector collections", "data", &["-y", "chroma-mcp-server"], &["chroma", "vector", "collection"], ""),
        entry("neo4j", "Neo4j graph queries", "data", &["-y", "neo4j-mcpserver"], &["neo4j", "graph", "cypher"], "NEO4J_PASSWORD"),
        entry("couchdb", "CouchDB documents", "data", &["-y", "couchdb-mcp-server"], &["couchdb", "document", "database"], "COUCHDB_URL"),
        entry("dynamodb", "DynamoDB tables and items", "data", &["-y", "aws-dynamodb-mcp-server"], &["dynamodb", "aws", "table"], "AWS_ACCESS_KEY_ID,AWS_SECRET_ACCESS_KEY"),
        entry("firestore", "Firestore documents", "data", &["-y", "mcpfirestoredb"], &["firestore", "firebase", "document"], "GOOGLE_APPLICATION_CREDENTIALS"),
        entry("google-sheets", "Google Sheets cells", "docs", &["-y", "mcp-google-sheets-full"], &["sheets", "spreadsheet", "google"], "GOOGLE_CREDENTIALS_PATH"),
        entry("microsoft-teams", "Microsoft Teams channels", "messaging", &["-y", "teams-mcp-server"], &["teams", "microsoft", "channel"], "TEAMS_ACCESS_TOKEN"),
        entry("outlook", "Outlook mail and calendar", "messaging", &["-y", "outlook-mcp-server"], &["outlook", "email", "microsoft"], "OUTLOOK_ACCESS_TOKEN"),
        entry("signal", "Signal messages", "messaging", &["-y", "signal-mcp-server"], &["signal", "chat", "message"], "SIGNAL_ACCOUNT"),
        entry("matrix", "Matrix rooms and messages", "messaging", &["-y", "matrix-mcp-server"], &["matrix", "room", "message"], "MATRIX_ACCESS_TOKEN"),
        entry("reddit", "Reddit posts and comments", "web", &["-y", "reddit-mcp-server"], &["reddit", "post", "comment"], "REDDIT_CLIENT_SECRET"),
        entry("twitter-x", "X posts and timelines", "web", &["-y", "twitter-mcp-server"], &["twitter", "x", "post"], "TWITTER_BEARER_TOKEN"),
        entry("linkedin", "LinkedIn profiles and posts", "web", &["-y", "linkedin-mcp-server"], &["linkedin", "profile", "post"], "LINKEDIN_ACCESS_TOKEN"),
        entry("hackernews", "Hacker News stories", "web", &["-y", "hackernews-mcp-server"], &["hackernews", "story", "news"], ""),
        entry("wikipedia", "Wikipedia articles", "web", &["-y", "wikipedia-mcp-server"], &["wikipedia", "article", "encyclopedia"], ""),
        entry("arxiv", "arXiv papers", "web", &["-y", "arxiv-mcp-server"], &["arxiv", "paper", "research"], ""),
        entry("openweather", "Weather forecasts", "utility", &["-y", "drtrips-openweather-mcp-server"], &["weather", "forecast", "rain"], "OPENWEATHER_API_KEY"),
        entry("alpha-vantage", "Stock and forex data", "payments", &["-y", "alpha-vantage-mcp-server"], &["stock", "forex", "market"], "ALPHA_VANTAGE_API_KEY"),
        entry("coinmarketcap", "Crypto prices", "payments", &["-y", "@pullapi/coinmarketcap-scraper-mcp"], &["crypto", "coin", "price"], "COINMARKETCAP_API_KEY"),
        entry("quickbooks", "QuickBooks invoices", "payments", &["-y", "quickbooks-mcp"], &["quickbooks", "invoice", "accounting"], "QUICKBOOKS_ACCESS_TOKEN"),
        entry("xero", "Xero accounting", "payments", &["-y", "xero-mcp"], &["xero", "invoice", "accounting"], "XERO_ACCESS_TOKEN"),
        entry("square", "Square payments and catalog", "payments", &["-y", "square-mcp-server"], &["square", "payment", "catalog"], "SQUARE_ACCESS_TOKEN"),
        entry("adyen", "Adyen payments", "payments", &["-y", "@adyen/mcp"], &["adyen", "payment", "checkout"], "ADYEN_API_KEY"),
        entry("sketch", "Sketch designs", "design", &["-y", "sketch-mcp-server"], &["sketch", "design", "artboard"], "SKETCH_ACCESS_TOKEN"),
        entry("atlassian", "Atlassian Jira and Confluence", "code", &["-y", "atlassian-mcp-server"], &["atlassian"], "ATLASSIAN_API_TOKEN"),
        entry("codecov", "Codecov coverage", "code", &["-y", "codecov-mcp-server"], &["codecov"], "CODECOV_TOKEN"),
        entry("deepsource", "DeepSource analysis", "code", &["-y", "deepsource-mcp-server"], &["deepsource"], "DEEPSOURCE_TOKEN"),
        entry("render", "Render services and deploys", "code", &["-y", "@betterhunt/render-mcp-server"], &["render"], "RENDER_API_KEY"),
        entry("railway", "Railway projects", "code", &["-y", "railway-mcp-server"], &["railway"], "RAILWAY_TOKEN"),
        entry("heroku", "Heroku apps", "code", &["-y", "@heroku/mcp-server"], &["heroku"], "HEROKU_API_KEY"),
        entry("digitalocean", "DigitalOcean droplets", "code", &["-y", "@digitalocean/mcp"], &["digitalocean"], "DIGITALOCEAN_TOKEN"),
        entry("linode", "Linode instances", "code", &["-y", "@takashito/linode-mcp-server"], &["linode"], "LINODE_TOKEN"),
        entry("vultr", "Vultr instances", "code", &["-y", "vultr-mcp-server"], &["vultr"], "VULTR_API_KEY"),
        entry("hetzner", "Hetzner servers", "code", &["-y", "hetzner-mcp-server"], &["hetzner"], "HETZNER_API_TOKEN"),
        entry("cloudinary", "Cloudinary media", "files", &["-y", "cloudinary-mcp-server"], &["cloudinary"], "CLOUDINARY_API_KEY"),
        entry("backblaze", "Backblaze B2 buckets", "files", &["-y", "@backblaze-labs/b2-mcp"], &["backblaze"], "B2_APPLICATION_KEY"),
        entry("minio", "MinIO object storage", "files", &["-y", "minio-mcp-server"], &["minio"], "MINIO_ACCESS_KEY"),
        entry("nextcloud", "Nextcloud files", "files", &["-y", "nextcloud-mcp-server"], &["nextcloud"], "NEXTCLOUD_PASSWORD"),
        entry("clickhouse", "ClickHouse analytics queries", "data", &["-y", "clickhouse-mcp-server"], &["clickhouse"], "CLICKHOUSE_PASSWORD"),
        entry("duckdb", "DuckDB local analytics", "data", &["-y", "duckdb-mcp"], &["duckdb"], ""),
        entry("mariadb", "MariaDB queries", "data", &["-y", "mariadb-mcp-server"], &["mariadb"], "MARIADB_URL"),
        entry("oracle-db", "Oracle database queries", "data", &["-y", "oracle-db-mcp-server"], &["oracle", "db"], "ORACLE_CONNECTION_STRING"),
        entry("mssql", "SQL Server queries", "data", &["-y", "mssql-mcp-server"], &["mssql"], "MSSQL_CONNECTION_STRING"),
        entry("cassandra", "Cassandra tables", "data", &["-y", "mcp-cassandra-server-uvipatil"], &["cassandra"], "CASSANDRA_CONTACT_POINTS"),
        entry("couchbase", "Couchbase buckets", "data", &["-y", "@couchbasedatabase/couchbase-mcp"], &["couchbase"], "COUCHBASE_PASSWORD"),
        entry("influxdb", "InfluxDB time series", "data", &["-y", "influxdb-mcp-server"], &["influxdb"], "INFLUX_TOKEN"),
        entry("timescaledb", "TimescaleDB hypertables", "data", &["-y", "timescaledb-mcp-server"], &["timescaledb"], "TIMESCALE_URL"),
        entry("upstash", "Upstash Redis and Kafka", "data", &["-y", "@upstash/mcp-server"], &["upstash"], "UPSTASH_API_KEY"),
        entry("appwrite", "Appwrite backend", "data", &["-y", "appwrite-mcp-server"], &["appwrite"], "APPWRITE_API_KEY"),
        entry("pocketbase", "PocketBase collections", "data", &["-y", "dynamic-pocketbase-mcp"], &["pocketbase"], "POCKETBASE_ADMIN_PASSWORD"),
        entry("directus", "Directus content", "docs", &["-y", "directus-mcp-server"], &["directus"], "DIRECTUS_TOKEN"),
        entry("strapi", "Strapi content", "docs", &["-y", "ainative-strapi-mcp-server"], &["strapi"], "STRAPI_API_TOKEN"),
        entry("contentful", "Contentful entries", "docs", &["-y", "@contentful/mcp-server"], &["contentful"], "CONTENTFUL_ACCESS_TOKEN"),
        entry("sanity", "Sanity datasets", "docs", &["-y", "@luminarylane/sanity-mcp-server"], &["sanity"], "SANITY_API_TOKEN"),
        entry("ghost", "Ghost blog posts", "docs", &["-y", "@mtane0412/ghost-mcp-server"], &["ghost"], "GHOST_ADMIN_API_KEY"),
        entry("docusaurus", "Docusaurus docs", "docs", &["-y", "docusaurus-mcp-server"], &["docusaurus"], ""),
        entry("mkdocs", "MkDocs documentation", "docs", &["-y", "@serverless-dna/mkdocs-mcp"], &["mkdocs"], ""),
        entry("shortcut", "Shortcut stories", "code", &["-y", "@shortcut/mcp"], &["shortcut"], "SHORTCUT_API_TOKEN"),
        entry("basecamp", "Basecamp projects", "utility", &["-y", "basecamp-mcp"], &["basecamp"], "BASECAMP_ACCESS_TOKEN"),
        entry("coda", "Coda docs and tables", "docs", &["-y", "coda-mcp-server"], &["coda"], "CODA_API_TOKEN"),
        entry("evernote", "Evernote notes", "docs", &["-y", "evernote-mcp-server"], &["evernote"], "EVERNOTE_TOKEN"),
        entry("bear-notes", "Bear notes", "docs", &["-y", "bear-mcp-server"], &["bear", "notes"], "BEAR_TOKEN"),
        entry("roam", "Roam graphs", "docs", &["-y", "roam-research-mcp"], &["roam"], "ROAM_API_TOKEN"),
        entry("logseq", "Logseq graphs", "docs", &["-y", "logseq-mcp-server"], &["logseq"], "LOGSEQ_TOKEN"),
        entry("joplin", "Joplin notes", "docs", &["-y", "joplin-mcp-server"], &["joplin"], "JOPLIN_TOKEN"),
        entry("dropbox-paper", "Dropbox Paper docs", "docs", &["-y", "dropbox-paper-mcp-server"], &["dropbox", "paper"], "DROPBOX_ACCESS_TOKEN"),
        entry("quip", "Quip documents", "docs", &["-y", "@zxkane/quip-mcp-server"], &["quip"], "QUIP_ACCESS_TOKEN"),
        entry("sharepoint", "SharePoint sites", "files", &["-y", "sharepoint-mcp-server"], &["sharepoint"], "SHAREPOINT_ACCESS_TOKEN"),
        entry("front", "Front inboxes", "messaging", &["-y", "front-mcp-server"], &["front"], "FRONT_API_TOKEN"),
        entry("freshdesk", "Freshdesk tickets", "messaging", &["-y", "freshdesk-mcp"], &["freshdesk"], "FRESHDESK_API_KEY"),
        entry("gorgias", "Gorgias support tickets", "messaging", &["-y", "gorgias-mcp-server"], &["gorgias"], "GORGIAS_API_KEY"),
        entry("crisp", "Crisp chat", "messaging", &["-y", "crisp-mcp-server"], &["crisp"], "CRISP_API_KEY"),
        entry("beehiiv", "beehiiv publications", "messaging", &["-y", "@mrfentmen/beehiiv-mcp"], &["beehiiv"], "BEEHIIV_API_KEY"),
        entry("substack", "Substack publications", "messaging", &["-y", "substack-mcp-plus"], &["substack"], "SUBSTACK_TOKEN"),
        entry("activecampaign", "ActiveCampaign contacts", "messaging", &["-y", "activecampaign-mcp-server"], &["activecampaign"], "ACTIVECAMPAIGN_API_KEY"),
        entry("klaviyo", "Klaviyo flows", "messaging", &["-y", "klaviyo-mcp-server"], &["klaviyo"], "KLAVIYO_API_KEY"),
        entry("postmark", "Postmark mail", "messaging", &["-y", "@activecampaign/postmark-mcp"], &["postmark"], "POSTMARK_SERVER_TOKEN"),
        entry("mailgun", "Mailgun mail", "messaging", &["-y", "@mailgun/mcp-server"], &["mailgun"], "MAILGUN_API_KEY"),
        entry("resend", "Resend mail", "messaging", &["-y", "resend-mcp-server"], &["resend"], "RESEND_API_KEY"),
        entry("lemonsqueezy", "Lemon Squeezy orders", "payments", &["-y", "lemonsqueezy-mcp-server"], &["lemonsqueezy"], "LEMONSQUEEZY_API_KEY"),
        entry("paddle", "Paddle subscriptions", "payments", &["-y", "@paddle/paddle-mcp"], &["paddle"], "PADDLE_API_KEY"),
        entry("gumroad", "Gumroad sales", "payments", &["-y", "gumroad-mcp"], &["gumroad"], "GUMROAD_ACCESS_TOKEN"),
        entry("wise", "Wise transfers", "payments", &["-y", "wise-mcp-server"], &["wise"], "WISE_API_TOKEN"),
        entry("mercury", "Mercury banking", "payments", &["-y", "mercury-mcp-server"], &["mercury"], "MERCURY_API_TOKEN"),
        entry("figma-comments", "Figma comments", "design", &["-y", "figma-comments-mcp-server"], &["figma", "comments"], "FIGMA_ACCESS_TOKEN"),
        entry("penpot", "Penpot designs", "design", &["-y", "penpot-mcp-server"], &["penpot"], "PENPOT_ACCESS_TOKEN"),
        entry("zeplin", "Zeplin screens", "design", &["-y", "@zeplin/mcp-server"], &["zeplin"], "ZEPLIN_ACCESS_TOKEN"),
        entry("drawio", "draw.io diagrams", "design", &["-y", "drawio-mcp-server"], &["drawio"], ""),
        entry("excalidraw", "Excalidraw scenes", "design", &["-y", "excalidraw-mcp-server"], &["excalidraw"], ""),
        entry("openai", "OpenAI models", "data", &["-y", "openai-mcp-server"], &["openai"], "OPENAI_API_KEY"),
        entry("gemini", "Gemini models", "data", &["-y", "gemini-mcp-server"], &["gemini"], "GEMINI_API_KEY"),
        entry("openrouter", "OpenRouter models", "data", &["-y", "openrouter-mcp-server"], &["openrouter"], "OPENROUTER_API_KEY"),
        entry("ollama", "Ollama local models", "data", &["-y", "ollama-mcp-server"], &["ollama"], ""),
        entry("braintree", "Braintree payments", "payments", &["-y", "@codespar/mcp-braintree"], &["braintree"], "BRAINTREE_ACCESS_TOKEN"),
        entry("brex", "Brex spend management", "payments", &["-y", "mcp-brex"], &["brex"], "BREX_API_TOKEN"),
        entry("buttondown", "Buttondown newsletters", "messaging", &["-y", "buttondown-mcp"], &["buttondown"], "BUTTONDOWN_API_KEY"),
        entry("chargebee", "Chargebee subscriptions", "payments", &["-y", "@codespar/mcp-chargebee"], &["chargebee"], "CHARGEBEE_API_KEY"),
        entry("codesandbox", "CodeSandbox projects", "code", &["-y", "@techlibs/codesandbox-mcp"], &["codesandbox"], "CODESANDBOX_API_KEY"),
        entry("convertkit", "Kit ConvertKit subscribers and broadcasts", "messaging", &["-y", "convertkit-mcp"], &["convertkit"], "CONVERTKIT_API_KEY"),
        entry("customerio", "Customer.io customers and segments", "messaging", &["-y", "customerio-mcp"], &["customerio"], "CUSTOMERIO_API_KEY"),
        entry("dependabot", "Dependabot alerts", "code", &["-y", "@imenam/mcp-dependabot-tracker"], &["dependabot"], "GITHUB_TOKEN"),
        entry("flyio", "Fly.io apps", "code", &["-y", "fly-io-mcp-server"], &["flyio"], "FLY_API_TOKEN"),
        entry("framer", "Framer project bridge", "design", &["-y", "framer-mcp-bridge"], &["framer"], ""),
        entry("gitbook", "GitBook docs search", "docs", &["-y", "gitbook-mcp"], &["gitbook"], "GITBOOK_API_TOKEN"),
        entry("google-docs", "Google Docs Drive Sheets Gmail Calendar", "docs", &["-y", "@davidianstyle/google-mcp"], &["google-docs"], "GOOGLE_CREDENTIALS_PATH"),
        entry("groq", "Groq models", "data", &["-y", "@mrfentmen/groq-mcp"], &["groq"], "GROQ_API_KEY"),
        entry("guru", "Guru knowledge cards", "docs", &["-y", "guru-mcp"], &["guru"], "GURU_API_TOKEN"),
        entry("helpscout", "Help Scout conversations", "messaging", &["-y", "erica-helpscout-mcp"], &["helpscout"], "HELPSCOUT_ACCESS_TOKEN"),
        entry("hugo", "Hugo sites", "docs", &["-y", "@jmrgrav/mcp-hugo-server-go"], &["hugo"], ""),
        entry("jekyll", "Jekyll projects", "docs", &["-y", "jekyll-component-mcp"], &["jekyll"], ""),
        entry("missive", "Missive inbox", "messaging", &["-y", "missive-mcp"], &["missive"], "MISSIVE_API_TOKEN"),
        entry("mistral", "Mistral models and OCR", "data", &["-y", "mistral-mcp"], &["mistral"], "MISTRAL_API_KEY"),
        entry("neon", "Neon Postgres databases", "data", &["-y", "@robinson_ai_systems/neon-mcp"], &["neon"], "NEON_API_KEY"),
        entry("owncloud", "ownCloud shares", "files", &["-y", "owncloud-mcp"], &["owncloud"], "OWNCLOUD_TOKEN"),
        entry("paypal", "PayPal payments", "payments", &["-y", "@imazhar101/mcp-paypal-server"], &["paypal"], "PAYPAL_CLIENT_ID,PAYPAL_CLIENT_SECRET"),
        entry("recurly", "Recurly subscriptions", "payments", &["-y", "recurly-mcp"], &["recurly"], "RECURLY_API_KEY"),
        entry("seafile", "Seafile libraries", "files", &["-y", "seafile-mcp"], &["seafile"], "SEAFILE_TOKEN"),
        entry("slab", "Slab knowledge base", "docs", &["-y", "@russwyte/slabby"], &["slab"], "SLAB_API_TOKEN"),
        entry("smartsheet", "Smartsheet sheets", "docs", &["-y", "@iflow-mcp/smartsheet-server"], &["smartsheet"], "SMARTSHEET_ACCESS_TOKEN"),
        entry("stackblitz", "StackBlitz projects", "code", &["-y", "stackblitz-mcp"], &["stackblitz"], ""),
        entry("standard-notes", "Standard Notes encrypted notes", "docs", &["-y", "standardnotes-mcp"], &["standard-notes"], ""),
        entry("tldraw", "tldraw diagrams", "design", &["-y", "codex-tldraw-mcp"], &["tldraw"], ""),
        entry("together", "Together AI images", "data", &["-y", "together-mcp"], &["together"], "TOGETHER_API_KEY"),
        entry("turso", "Turso libSQL databases", "data", &["-y", "mcp-turso"], &["turso"], "TURSO_AUTH_TOKEN"),
        entry("wasabi", "Wasabi storage", "files", &["-y", "@wasabis3/mcp"], &["wasabi"], "WASABI_ACCESS_KEY_ID"),
    ]
}

pub fn catalog_search(query: &str) -> Vec<&'static CatalogEntry> {
    // Token search: every query word must match a whole word (or its
    // plural) in slug/category/keywords/description. Substring matching
    // made "digital" hit the git plugin and "a" hit almost everything.
    // Query cap (regression addendum): a pasted mega-query froze
    // the GUI frame; 8 words is plenty for a catalog search.
    let capped: String = query.chars().take(128).collect();
    let words: Vec<String> = capped.to_lowercase()
        .split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty())
        .take(8)
        .map(|w| w.to_string()).collect();
    if words.is_empty() { return catalog_cached().iter().collect(); }
    let hit = |word: &str, hay: &str| {
        hay.split(|c: char| !c.is_alphanumeric()).any(|h| {
            h == word || h.strip_suffix('s') == Some(word)
                || word.strip_suffix('s') == Some(h)
                // Prefix from 3 chars: "gith"/"postg" find their
                // plugin; 1-2 chars stay whole-word so "gi"
                // cannot flood (regression audit).
                || (word.len() >= 3 && h.starts_with(word))
        })
    };
    // Haystacks are static like the catalog (regression): building
    // 224 lowercased strings per frame while typing in Settings
    // was pure allocation.
    static HAYS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    let hays = HAYS.get_or_init(|| catalog_cached().iter().map(|e|
        // command/args/needs_env included (regression addendum):
        // searching the env var or package name found nothing.
        format!("{} {} {} {} {} {} {} {}", e.slug, e.name, e.category,
            e.description, e.keywords.join(" "), e.command,
            e.args.join(" "), e.needs_env).to_lowercase()).collect());
    catalog_cached().iter().zip(hays.iter())
        .filter(|(_, hay)| words.iter().all(|w| hit(w, hay)))
        .map(|(e, _)| e).collect()
}

/// Hash of the manifest catalog_install would write for this
/// entry (regression audit): install/enable consent binds THIS,
/// computed from the catalog fields the owner read, never a
/// re-read that a swapped manifest could poison.
pub fn catalog_manifest_hash(e: &CatalogEntry) -> String {
    crate::team::manifest_hash(&crate::team::Plugin {
        name: e.name.clone(), command: e.command.clone(),
        args: e.args.clone(), description: e.description.clone(),
        keywords: e.keywords.clone(), tool: String::new(),
        needs_env: e.needs_env.clone(),
    })
}

/// Package base of a catalog/manifest arg list (first
/// non-flag arg, version stripped), for pin validation.
fn package_base(command: &str, args: &[String]) -> Option<String> {
    let pkg = args.iter().find(|a| !a.starts_with('-'))?;
    Some(if command == "uvx" {
        pkg.split("==").next().unwrap_or(pkg).to_string()
    } else if let Some(at) = pkg.rfind('@').filter(|at| *at > 0) {
        pkg[..at].to_string()
    } else {
        pkg.clone()
    })
}

/// Install = write plugins/<slug>.json manifest. Refuses overwrite so a
/// hand-edited manifest is never clobbered.
pub fn catalog_install(store: &Store, slug: &str) -> Result<PathBuf, String> {
    let e = catalog().into_iter().find(|e| e.slug == slug)
        .ok_or_else(|| format!("No catalog plugin '{slug}'. Run: ineedspace catalog list"))?;
    let dir = store.root.join("plugins");
    fs::create_dir_all(&dir).map_err(|err| err.to_string())?;
    let path = dir.join(format!("{slug}.json"));
    let manifest = serde_json::json!({
        "name": e.name, "command": e.command, "args": e.args,
        "description": e.description, "keywords": e.keywords, "tool": "",
        "needs_env": e.needs_env, "verified": e.verified
    });
    // Check + write under the plugins lock, atomically: a crash
    // mid-install must not leave a partial manifest that then
    // blocks reinstall forever as "already exists".
    let _lock = FileLock::acquire(&store.root.join("plugins.lock"))
        .map_err(|err| err.to_string())?;
    if path.exists() {
        return Err(format!("{} already exists; delete it first if you want a fresh manifest.", path.display()));
    }
    write_atomic(&path, serde_json::to_string_pretty(&manifest).unwrap().as_bytes())
        .map_err(|err| err.to_string())?;
    Ok(path)
}

/// Pinned version of an installed plugin manifest, if its package
/// arg carries one (`pkg@1.2.3` for npx, `pkg==1.2.3` for uvx).
/// Unpinned means "latest at first run", stated honestly in lists.
pub fn plugin_pinned_version(command: &str, args: &[String]) -> Option<String> {
    let pkg = args.iter().find(|a| !a.starts_with('-'))?;
    if command == "uvx" {
        return pkg.split_once("==").map(|(_, v)| v.to_string()).filter(|v| !v.is_empty());
    }
    // Scoped npm names start with @; the version @ is the last one.
    let at = pkg.rfind('@')?;
    if at == 0 { return None; }
    let v = &pkg[at + 1..];
    (!v.is_empty()).then(|| v.to_string())
}

/// Pin an installed catalog plugin to an exact version by rewriting
/// its manifest package arg. The version is the owner's choice;
/// nothing is downloaded or verified against a registry here.
pub fn catalog_pin(store: &Store, slug: &str, version: &str)
    -> Result<(PathBuf, Vec<String>), String> {
    let version = version.trim();
    if version.is_empty()
        || !version.chars().next().map(|c| c.is_ascii_alphanumeric()).unwrap_or(false)
        || version.contains("..")
        || !version.chars().all(|c| c.is_ascii_alphanumeric() || ".-+_".contains(c))
    {
        return Err(format!("Version '{version}' is not a plain version like 1.2.3."));
    }
    // Slug must be a catalog slug, never a path: "../x" used to read
    // and rewrite any JSON file outside plugins/.
    let Some(entry) = catalog_cached().iter().find(|e| e.slug == slug) else {
        return Err(format!("No catalog plugin '{slug}'. Run: ineedspace catalog list"));
    };
    let entry = entry.clone();
    let path = store.root.join("plugins").join(format!("{slug}.json"));
    let (old_hash, new_hash) = {
        let _lock = FileLock::acquire(&store.root.join("plugins.lock"))
            .map_err(|err| err.to_string())?;
        let text = crate::store::read_text_guarded(&path, 256 * 1024).map_err(|_| {
            format!("No installed plugin '{slug}'. Install it first: ineedspace catalog install {slug}")
        })?;
        let mut manifest: serde_json::Value =
            serde_json::from_str(&text).map_err(|e| format!("Manifest {slug}.json is broken: {e}"))?;
        // Pin only the catalog plugin itself: a hand-edited
        // manifest under this slug with another name/package
        // must not get its package pinned by catalog trust.
        if manifest["name"].as_str() != Some(slug) {
            return Err(format!(
                "Manifest {slug}.json is named '{}', not '{slug}'; not pinning a manifest that is not the catalog plugin.",
                manifest["name"].as_str().unwrap_or("")));
        }
        let command = manifest["command"].as_str().unwrap_or("").to_string();
        if command != entry.command {
            return Err(format!(
                "Manifest {slug}.json runs '{command}', not the catalog '{}'; not pinning.",
                entry.command));
        }
        let old_plugin: Option<crate::team::Plugin> =
            serde_json::from_str(&text).ok();
        let args = manifest["args"].as_array_mut()
            .ok_or_else(|| format!("Manifest {slug}.json has no args list."))?;
        let pkg = args.iter_mut().find(|a| a.as_str().map(|t| !t.starts_with('-')).unwrap_or(false))
            .ok_or_else(|| format!("Manifest {slug}.json has no package arg to pin."))?;
        let current = pkg.as_str().unwrap_or("").to_string();
        let base = package_base(&command, &[current.clone()]).unwrap_or_default();
        if Some(&base) != package_base(&entry.command, &entry.args).as_ref() {
            return Err(format!(
                "Manifest {slug}.json runs package '{base}', not the catalog package; not pinning."));
        }
        *pkg = serde_json::Value::String(if command == "uvx" {
            format!("{base}=={version}")
        } else {
            format!("{base}@{version}")
        });
        manifest["pinned_version"] = serde_json::Value::String(version.to_string());
        write_atomic(&path, serde_json::to_string_pretty(&manifest).unwrap().as_bytes())
            .map_err(|e| e.to_string())?;
        let new_plugin: Option<crate::team::Plugin> =
            serde_json::from_value(manifest).ok();
        (old_plugin.map(|p| crate::team::manifest_hash(&p)),
         new_plugin.map(|p| crate::team::manifest_hash(&p)))
    };
    // Owner pinning is consent to the pinned manifest, but only
    // for agents whose tick bound the exact pre-pin manifest:
    // carry those entries to the new hash (plugins.lock already
    // released; mutate_agent takes agents.lock, never nested).
    // Stale/legacy entries stay stale and need a re-tick.
    let mut carried = Vec::new();
    if let (Some(old), Some(new)) = (old_hash, new_hash) {
        for agent in store.agents() {
            if agent.plugin_consented(slug, &old) {
                let (slug_owned, new_owned) = (slug.to_string(), new.clone());
                if store.mutate_agent(&agent.id, |a| {
                    a.set_plugin_consent(&slug_owned, &new_owned);
                }).is_ok() {
                    carried.push(agent.name);
                }
            }
        }
    }
    Ok((path, carried))
}

// ---------- computer-use driver gate ----------

/// Computer use is OFF unless the owner turns it on with
/// INEEDSPACE_CUA=1. Actions run through a user-chosen local driver
/// command (INEEDSPACE_CUA_CMD, receives action JSON on stdin, prints
/// result), every action is audit-logged, and click/type need an
/// explicit confirm flag from the caller. No driver = plain error.
#[derive(Clone, Debug, PartialEq)]
pub enum CuaAction {
    Screenshot,
    Click { x: i32, y: i32 },
    Type { text: String },
    Key { key: String },
}

impl CuaAction {
    pub fn label(&self) -> String {
        match self {
            CuaAction::Screenshot => "screenshot".into(),
            CuaAction::Click { x, y } => format!("click {x},{y}"),
            CuaAction::Type { text } => format!("type {} chars", text.chars().count()),
            CuaAction::Key { key } => format!("key {key}"),
        }
    }
    fn needs_confirm(&self) -> bool { !matches!(self, CuaAction::Screenshot) }
    /// Reject actions no driver should ever see: negative/huge
    /// coordinates (xdotool would parse "-100" as an option), empty
    /// or unbounded type/key payloads.
    pub fn validate(&self) -> Result<(), String> {
        match self {
            CuaAction::Screenshot => Ok(()),
            CuaAction::Click { x, y } if (0..=100_000).contains(x) && (0..=100_000).contains(y) => Ok(()),
            CuaAction::Click { x, y } => Err(format!("Click coordinates {x},{y} are off-screen.")),
            CuaAction::Type { text } if !text.is_empty() && text.len() <= 10_000 => Ok(()),
            CuaAction::Type { .. } => Err("Type action needs 1..=10000 characters of text.".into()),
            CuaAction::Key { key } if !key.is_empty() && key.len() <= 64
                && !key.chars().any(|c| c.is_control() || c == ' ') => Ok(()),
            CuaAction::Key { key } => Err(format!("Not a single key name: {key}")),
        }
    }
    fn json(&self) -> serde_json::Value {
        match self {
            CuaAction::Screenshot => serde_json::json!({"action":"screenshot"}),
            CuaAction::Click { x, y } => serde_json::json!({"action":"click","x":x,"y":y}),
            CuaAction::Type { text } => serde_json::json!({"action":"type","text":text}),
            CuaAction::Key { key } => serde_json::json!({"action":"key","key":key}),
        }
    }
}

pub fn cua_enabled() -> bool {
    std::env::var("INEEDSPACE_CUA").map(|v| v == "1").unwrap_or(false)
}

pub fn cua_run(store: &Store, action: &CuaAction, confirmed: bool) -> Result<String, String> {
    cua_run_with(store, action, confirmed, cua_enabled(),
        std::env::var("INEEDSPACE_CUA_CMD").ok().as_deref())
}

pub fn cua_run_with(store: &Store, action: &CuaAction, confirmed: bool, enabled: bool, cmd: Option<&str>) -> Result<String, String> {
    action.validate()?;
    if !enabled {
        return Err("Computer use is off. The owner enables it with INEEDSPACE_CUA=1; agents cannot turn it on.".into());
    }
    if action.needs_confirm() && !confirmed {
        return Err(format!("Computer-use '{}' needs owner confirmation first.", action.label()));
    }
    let cmd = match cmd.filter(|c| !c.trim().is_empty()) {
        Some(c) => c,
        None => return cua_builtin(store, action),
    };
    let mut parts = cmd.split_whitespace();
    let program = parts.next().unwrap_or("").to_string();
    let args: Vec<String> = parts.map(|s| s.to_string()).collect();
    let payload = format!("{}\n", action.json());
    // Hard deadline + capped output: a hung driver must not wedge
    // the caller (remote-input approve runs this on a worker).
    let mut driver_cmd = std::process::Command::new(&program);
    crate::harness::clean_env(&mut driver_cmd);
    driver_cmd.args(&args);
    let run = crate::child::run_output(
        &mut driver_cmd,
        &format!("Computer-use driver '{program}'"),
        Some(payload.as_bytes()),
        std::time::Duration::from_secs(30), 64 * 1024);
    // Audit every attempt, success or not, without typed text content.
    let log = store.root.join("cua-audit.jsonl");
    if let Ok(mut f) = crate::store::open_append_guarded(&log) {
        let _ = writeln!(f, "{}", serde_json::json!({
            "ts_ms": now_ms(), "action": action.label(),
            "ok": run.as_ref().map(|o| o.status.success()).unwrap_or(false)
        }));
    }
    let out = run?;
    if !out.status.success() {
        return Err(format!("Computer-use driver exited {}: {}",
            out.status, String::from_utf8_lossy(&out.stderr).chars().take(200).collect::<String>()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}


/// Builtin driver: screenshot via capture_screen, click/type/key via
/// xdotool/ydotool when installed. Same audit log, no typed text.
fn cua_builtin(store: &Store, action: &CuaAction) -> Result<String, String> {
    let result = match action {
        CuaAction::Screenshot => {
            let cmd = std::env::var("INEEDSPACE_CAPTURE_CMD").ok();
            capture_screen(store, cmd.as_deref())
                .map(|(p, w, h)| format!("screenshot {} {w}x{h}", p.display()))
        }
        _ => {
            let argv = driver_argv(action).ok_or(
                "No input driver found. Install xdotool (X11) or ydotool (Wayland), or set INEEDSPACE_CUA_CMD.")?;
            let mut tool_cmd = std::process::Command::new(&argv[0]);
            crate::harness::clean_env(&mut tool_cmd);
            tool_cmd.args(&argv[1..]);
            crate::child::run_output(
                &mut tool_cmd,
                &format!("Driver '{}'", argv[0]), None,
                std::time::Duration::from_secs(15), 64 * 1024)
                .and_then(|out| if out.status.success() { Ok(format!("{} done via {}", action.label(), argv[0])) }
                    else { Err(format!("Driver '{}' exited {}: {}", argv[0], out.status,
                        String::from_utf8_lossy(&out.stderr).chars().take(200).collect::<String>())) })
        }
    };
    if let Ok(mut f) = crate::store::open_append_guarded(&store.root.join("cua-audit.jsonl")) {
        let _ = writeln!(f, "{}", serde_json::json!({
            "ts_ms": now_ms(), "action": action.label(), "ok": result.is_ok(), "driver": "builtin"
        }));
    }
    result
}

// ---------- remote pairing (localhost API join codes) ----------

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Pairing {
    pub code: String,
    pub expires_ms: u128,
    pub used: bool,
    #[serde(default)]
    pub attempts: u32,
}

fn pairing_path(store: &Store) -> PathBuf { store.root.join("remote-pairing.json") }

fn rand_digits(n: usize) -> String {
    // OS RNG on every platform (BCryptGenRandom on Windows via
    // store::os_random_bytes); rejection sampling avoids modulo bias.
    // The old fallback derived digits from the clock on Windows, which
    // made pairing codes guessable.
    let mut out = String::with_capacity(n);
    while out.len() < n {
        for b in crate::store::os_random_bytes(16) {
            if b < 250 && out.len() < n { out.push(char::from(b'0' + b % 10)); }
        }
    }
    out
}

/// Create a one-time 6-digit pairing code, valid 10 minutes. The owner
/// shows it on this machine; a remote client redeems it once.
/// Remove a file, NotFound is success, anything else is an
/// error the caller must surface (regression audit): revocation
/// that silently failed left the old token valid.
fn remove_checked(path: &std::path::Path) -> std::io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

pub fn remote_pair_create(store: &Store) -> std::io::Result<Pairing> {
    // Serialize create vs redeem across processes: without the lock a
    // redeem could burn the old code after a new one was written, or
    // two redeems could both read used=false.
    let _lock = FileLock::acquire(&store.root.join("remote.lock"))?;
    // Burn the old code FIRST and fail closed (regression): if
    // writing the new code then fails, no code is redeemable,
    // instead of the old one surviving a rotation the owner
    // believed happened. A fresh code also revokes any live
    // paired session AND its queued frames/input, with every
    // removal checked: an ignored failure left the old scoped
    // token valid into the new session.
    remove_checked(&pairing_path(store))?;
    remove_checked(&remote_dir(store).join("paired"))?;
    remove_checked(&remote_dir(store).join("live"))?;
    remove_checked(&remote_dir(store).join("frames.jsonl"))?;
    remove_checked(&remote_dir(store).join("input.jsonl"))?;
    remove_checked(&remote_dir(store).join("session-token"))?;
    let p = Pairing { code: rand_digits(6), expires_ms: now_ms() + 600_000, used: false, attempts: 0 };
    write_atomic_private(&pairing_path(store), serde_json::to_string(&p).unwrap().as_bytes())?;
    Ok(p)
}

/// Redeem: correct + fresh + unused code burns it and returns true.
/// Wrong/expired/reused all fail the same plain way.
pub fn remote_pair_redeem(store: &Store, code: &str) -> bool {
    remote_pair_redeem_at(store, code, now_ms())
}

/// Redeem and mint the scoped session token: frames + input only,
/// never the full API (mail/agents). Expires with the paired
/// session (30 min), revoked by a new pair code or stream stop.
/// The viewer redeems the 6-digit code for this token, so the
/// full api-token.txt value never leaves the host machine.
pub fn remote_pair_redeem_scoped(store: &Store, code: &str) -> Option<String> {
    remote_redeem_inner(store, code, now_ms())
}

/// Constant-time check of a scoped session token.
pub fn remote_scoped_token_ok(store: &Store, presented: &str) -> bool {
    if presented.is_empty() || !remote_paired(store) { return false; }
    let Ok(text) = crate::store::read_text_guarded(&remote_dir(store).join("session-token"), 4096) else {
        return false;
    };
    let mut lines = text.lines();
    let expiry: u128 = lines.next().and_then(|s| s.trim().parse().ok()).unwrap_or(0);
    let expected = lines.next().unwrap_or("").trim();
    if expected.is_empty() || now_ms() > expiry { return false; }
    presented.len() == expected.len() && {
        let mut diff = 0u8;
        for (a, b) in presented.bytes().zip(expected.bytes()) { diff |= a ^ b; }
        diff == 0
    }
}

pub fn remote_pair_redeem_at(store: &Store, code: &str, now: u128) -> bool {
    remote_redeem_inner(store, code, now).is_some()
}

fn remote_redeem_inner(store: &Store, code: &str, now: u128) -> Option<String> {
    // Whole read-check-burn under one cross-process lock, and success
    // only if the burn actually persisted: a failed write must not
    // report paired while the code stays redeemable.
    let Ok(_lock) = FileLock::acquire(&store.root.join("remote.lock")) else { return None };
    let Ok(text) = crate::store::read_text_guarded(&pairing_path(store), 4096) else { return None };
    let Ok(mut p) = serde_json::from_str::<Pairing>(&text) else { return None };
    if p.used || now > p.expires_ms || p.attempts >= 5 { return None; }
    if p.code != code.trim() {
        // Brute-force brake: 5 wrong tries burn the code.
        p.attempts += 1;
        if p.attempts >= 5 { p.used = true; }
        let _ = write_atomic_private(&pairing_path(store), serde_json::to_string(&p).unwrap().as_bytes());
        return None;
    }
    p.used = true;
    if write_atomic_private(&pairing_path(store), serde_json::to_string(&p).unwrap().as_bytes()).is_err() {
        return None;
    }
    // Paired marker gates streaming. Written inside the same lock so
    // start/stop cannot observe a half-paired state.
    let dir = remote_dir(store);
    if fs::create_dir_all(&dir).is_err() { return None; }
    // Screen frames live here: owner-only directory
    // (0700 unix, owner-only DACL on Windows).
    if crate::store::restrict_private(&dir).is_err() {
        return None;
    }
    // Mint scoped token first (OS RNG, 0600 from birth): if this
    // fails the session must not end up paired without a token.
    let hex: String = crate::store::os_random_bytes(16)
        .iter().map(|b| format!("{b:02x}")).collect();
    let token = format!("remote-{hex}");
    let body = format!("{}\n{token}\n", now + 1_800_000);
    let path = dir.join("session-token");
    if write_atomic_private(&path, body.as_bytes()).is_err() { return None; }
    // Paired marker last; roll the token back if it fails.
    if write_atomic_private(&dir.join("paired"), now.to_string().as_bytes()).is_err() {
        let _ = fs::remove_file(&path);
        return None;
    }
    Some(token)
}

/// True after a pairing code was redeemed and until streaming stops.
pub fn remote_paired(store: &Store) -> bool {
    // Paired sessions expire after 30 minutes.
    let now = now_ms();
    crate::store::read_text_guarded(&remote_dir(store).join("paired"), 4096)
        .ok().and_then(|s| s.trim().parse::<u128>().ok())
        // Future timestamps (tampered/clock skew) must not extend
        // the session indefinitely; allow 60 s of skew.
        .map(|t| t <= now + 60_000 && now <= t + 1_800_000).unwrap_or(false)
}


// ---------- remote streaming core (paired session, frame queue) ----------

/// A paired remote session streams screen frames out and input events
/// in. Transport-agnostic core: frames are append-only JSONL with a
/// sequence number, a viewer polls `remote_frames_since`, input is
/// queued only while a session is live and click/type need the same
/// owner confirm as computer use. Real capture/transport plug in via
/// the owner driver; the mock test proves the queue end to end.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct RemoteFrame { pub seq: u64, pub ts_ms: u128, pub kind: String, pub data: String }

fn remote_dir(store: &Store) -> PathBuf { store.root.join("remote") }

fn frame_lock(store: &Store) -> std::io::Result<FileLock> {
    // One lock for pair/redeem/start/stop/frames: split locks let a
    // redeem resurrect a session the owner just stopped.
    fs::create_dir_all(remote_dir(store))?;
    FileLock::acquire(&store.root.join("remote.lock"))
}

pub fn remote_stream_start(store: &Store) -> std::io::Result<()> {
    if !remote_paired(store) {
        return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied,
            "Remote streaming needs a paired session first: ineedspace remote pair, then redeem the code."));
    }
    let _lock = frame_lock(store)?;
    if remote_stream_live(store) {
        return Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists,
            "Remote streaming is already live. Stop it first."));
    }
    // Re-check under the lock: stop may have unpaired us meanwhile.
    if !remote_paired(store) {
        return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied,
            "Remote streaming needs a paired session first: ineedspace remote pair, then redeem the code."));
    }
    // Fresh session, fresh queue: stale frames/input from a previous
    // session must never leak into this one.
    remove_checked(&remote_dir(store).join("frames.jsonl"))?;
    remove_checked(&remote_dir(store).join("input.jsonl"))?;
    write_atomic(&remote_dir(store).join("live"), b"1")
}
pub fn remote_stream_stop(store: &Store) -> std::io::Result<()> {
    // Clear frames/input and end the paired session, under the frame
    // lock so a concurrent push cannot append after the clear.
    // Every removal checked and the outstanding pairing code
    // burned too (regression audit): stop used to ignore removal
    // errors, report stopped unconditionally, and leave an
    // unused code redeemable into a fresh paired session.
    let lock = frame_lock(store);
    let mut first_err: Option<std::io::Error> = lock.as_ref().err()
        .map(|e| std::io::Error::new(e.kind(), e.to_string()));
    for path in [
        remote_dir(store).join("live"),
        remote_dir(store).join("frames.jsonl"),
        remote_dir(store).join("input.jsonl"),
        remote_dir(store).join("paired"),
        remote_dir(store).join("session-token"),
        pairing_path(store),
    ] {
        if let Err(e) = remove_checked(&path) {
            if first_err.is_none() { first_err = Some(e); }
        }
    }
    match first_err { Some(e) => Err(e), None => Ok(()) }
}
pub fn remote_stream_live(store: &Store) -> bool { remote_dir(store).join("live").exists() }

pub fn remote_push_frame(store: &Store, kind: &str, data: &str) -> Result<RemoteFrame, String> {
    if data.len() > 2_000_000 { return Err("Frame too large (2MB cap). Lower capture quality.".into()); }
    // Viewer builds data:image/<kind>;base64,<data>: kind and data
    // must be exactly that shape, nothing smuggled through either.
    if !matches!(kind, "png" | "jpeg" | "jpg" | "webp" | "gif") {
        return Err(format!("Frame kind '{kind}' is not png/jpeg/webp/gif."));
    }
    let pad = data.bytes().rev().take_while(|b| *b == b'=').count();
    if data.is_empty() || data.len() % 4 != 0 || pad > 2
        || !data[..data.len() - pad].bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/')) {
        return Err("Frame data is not base64.".into());
    }
    // Seq assignment + append under the frame lock: concurrent pushers
    // otherwise mint duplicate seqs and interleave torn lines.
    let _lock = frame_lock(store).map_err(|e| e.to_string())?;
    if !remote_stream_live(store) || !remote_paired(store) {
        return Err("Remote session is not live. Pair first, then start streaming.".into());
    }
    // regression: work on raw lines, never parse 120 frames of up
    // to 2MB base64 just to mint the next seq / prune. Seq is the
    // first field we write; a foreign last line falls back to a
    // full parse for its seq.
    let path = remote_dir(store).join("frames.jsonl");
    let raw = crate::store::read_file_guarded(&path, 260 * 1024 * 1024)
        .unwrap_or_default();
    let lines: Vec<&[u8]> = raw.split(|b| *b == b'\n')
        .filter(|l| !l.iter().all(|b| b.is_ascii_whitespace())).collect();
    let last_seq = lines.last().and_then(|l| frame_seq_prefix(l)
        .or_else(|| serde_json::from_slice::<RemoteFrame>(l).ok().map(|f| f.seq)));
    let seq = last_seq.map(|s| s + 1).unwrap_or(1);
    let frame = RemoteFrame { seq, ts_ms: now_ms(), kind: kind.into(), data: data.into() };
    // Retain only the newest 120 frames: an all-day session must
    // not grow the queue (and every viewer poll re-reading it)
    // without bound. Seq stays monotonic across the prune.
    const KEEP: usize = 120;
    if lines.len() >= KEEP {
        let mut text = Vec::new();
        for l in &lines[lines.len() - (KEEP - 1)..] {
            text.extend_from_slice(l);
            text.push(b'\n');
        }
        text.extend_from_slice(serde_json::to_string(&frame).unwrap().as_bytes());
        text.push(b'\n');
        write_atomic_private(&path, &text).map_err(|e| e.to_string())?;
    } else {
        let mut f = crate::store::open_append_guarded_private(&path)
            .map_err(|e| e.to_string())?;
        // Pre-existing frames file may predate private mode.
        crate::store::restrict_private(&path).map_err(|e| e.to_string())?;
        writeln!(f, "{}", serde_json::to_string(&frame).unwrap()).map_err(|e| e.to_string())?;
        f.sync_data().map_err(|e| e.to_string())?;
    }
    Ok(frame)
}

/// Seq from the `{"seq":N,` prefix we write, without parsing
/// megabytes of base64 (regression). None for foreign lines.
fn frame_seq_prefix(line: &[u8]) -> Option<u64> {
    let rest = line.strip_prefix(b"{\"seq\":")?;
    let digits: usize = rest.iter().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 { return None; }
    std::str::from_utf8(&rest[..digits]).ok()?.parse().ok()
}

pub fn remote_frames_since(store: &Store, after_seq: u64) -> Vec<RemoteFrame> {
    crate::store::read_file_guarded(
        &remote_dir(store).join("frames.jsonl"), 260 * 1024 * 1024)
        .map(|bytes| bytes.split(|b| *b == b'\n')
            // Viewer polls every second: skip the JSON parse for
            // frames it already has (the common case is all).
            .filter(|l| frame_seq_prefix(l).map(|s| s > after_seq).unwrap_or(true))
            .filter_map(|l| serde_json::from_str::<RemoteFrame>(&String::from_utf8_lossy(l)).ok())
            .filter(|f| f.seq > after_seq).collect())
        .unwrap_or_default()
}

/// Newest frame seq, cheap (regression): the team route used to
/// parse every frame just to detect a stale-session viewer.
pub fn remote_newest_seq(store: &Store) -> u64 {
    let raw = crate::store::read_file_guarded(
        &remote_dir(store).join("frames.jsonl"), 260 * 1024 * 1024)
        .unwrap_or_default();
    // Scan backwards past torn/foreign tail lines: the newest
    // real frame is the last line that carries a seq.
    raw.rsplit(|b| *b == b'\n')
        .filter(|l| !l.iter().all(|b| b.is_ascii_whitespace()))
        .find_map(|l| frame_seq_prefix(l)
            .or_else(|| serde_json::from_slice::<RemoteFrame>(l).ok().map(|f| f.seq)))
        .unwrap_or(0)
}

/// One read for a viewer poll (regression audit): newest seq +
/// frames after `after`, resetting to 0 when the viewer is from
/// a previous session (seq restarted). Two full reads per poll
/// of a queue that can hold 120 x 2MB frames was the cost.
pub fn remote_frames_poll(store: &Store, after: u64) -> Vec<RemoteFrame> {
    let raw = crate::store::read_file_guarded(
        &remote_dir(store).join("frames.jsonl"), 260 * 1024 * 1024)
        .unwrap_or_default();
    let newest = raw.rsplit(|b| *b == b'\n')
        .filter(|l| !l.iter().all(|b| b.is_ascii_whitespace()))
        .find_map(|l| frame_seq_prefix(l))
        .unwrap_or(0);
    let from = if after > newest { 0 } else { after };
    raw.split(|b| *b == b'\n')
        .filter(|l| frame_seq_prefix(l).map(|s| s > from).unwrap_or(true))
        .filter_map(|l| serde_json::from_str::<RemoteFrame>(&String::from_utf8_lossy(l)).ok())
        .filter(|f| f.seq > from).collect()
}

fn base64_encode(bytes: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        out.push(T[(b[0] >> 2) as usize] as char);
        out.push(T[(((b[0] & 3) << 4) | (b[1] >> 4)) as usize] as char);
        out.push(if chunk.len() > 1 { T[(((b[1] & 15) << 2) | (b[2] >> 6)) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { T[(b[2] & 63) as usize] as char } else { '=' });
    }
    out
}

/// Producer wiring: capture the screen with the owner's capture
/// tool and push it as a PNG frame into the live remote session.
/// No capture tool = plain error, never a fake frame.
pub fn remote_capture_frame(store: &Store) -> Result<RemoteFrame, String> {
    if !remote_stream_live(store) || !remote_paired(store) {
        return Err("Remote session is not live. Pair first, then start streaming.".into());
    }
    let cmd = std::env::var("INEEDSPACE_CAPTURE_CMD").ok();
    let (path, _w, _h) = capture_screen(store, cmd.as_deref())?;
    let bytes = crate::store::read_file_guarded(&path, 32 * 1024 * 1024)
        .map_err(|e| e.to_string())?;
    remote_push_frame(store, "png", &base64_encode(&bytes))
}

/// One remote input event waiting for the owner on this machine.
/// The label is safe to show/log; the payload (typed text) lives
/// only in the 0600 queue file until the owner decides, and is
/// never copied into audit logs or API replies.
#[derive(Clone, Debug, PartialEq)]
pub struct RemotePending {
    pub id: String,
    pub ts_ms: u128,
    pub label: String,
    /// Exact payload for the OWNER's local surface only
    /// (GUI modal / CLI pending): approving typed text blind
    /// is not confirmation. API replies must use label only.
    pub preview: String,
}

const REMOTE_PENDING_TTL_MS: u128 = 600_000; // 10 minutes
const REMOTE_PENDING_CAP: usize = 20;

fn remote_input_path(store: &Store) -> PathBuf {
    remote_dir(store).join("input.jsonl")
}

/// Read queue entries (raw JSON values), dropping expired ones.
/// Caller holds the frame lock when it will rewrite the file.
fn remote_queue_entries(store: &Store) -> Vec<serde_json::Value> {
    let now = now_ms();
    crate::store::read_file_guarded(&remote_input_path(store), 4 * 1024 * 1024)
        .map(|bytes| bytes.split(|b| *b == b'\n')
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(
                &String::from_utf8_lossy(l)).ok())
            .filter(|v| v["id"].as_str().map(|i| !i.is_empty()).unwrap_or(false)
                && v["ts_ms"].as_u64()
                    .map(|t| (t as u128) <= now + 60_000
                        && now <= (t as u128) + REMOTE_PENDING_TTL_MS)
                    .unwrap_or(false))
            .collect())
        .unwrap_or_default()
}

fn remote_queue_write(store: &Store, entries: &[serde_json::Value]) -> Result<(), String> {
    let path = remote_input_path(store);
    if entries.is_empty() {
        let _ = fs::remove_file(&path);
        return Ok(());
    }
    let text: String = entries.iter()
        .map(|v| serde_json::to_string(v).unwrap() + "\n").collect();
    write_atomic_private(&path, text.as_bytes()).map_err(|e| e.to_string())
}

fn action_from_json(v: &serde_json::Value) -> Option<CuaAction> {
    let a = match v["kind"].as_str()? {
        "screenshot" => CuaAction::Screenshot,
        "click" => CuaAction::Click {
            x: i32::try_from(v["x"].as_i64()?).ok()?,
            y: i32::try_from(v["y"].as_i64()?).ok()?,
        },
        "type" => CuaAction::Type { text: v["text"].as_str()?.to_string() },
        "key" => CuaAction::Key { key: v["key"].as_str()?.to_string() },
        _ => return None,
    };
    a.validate().ok()?;
    Some(a)
}

/// Queue one remote input event for owner confirmation on this
/// machine. Nothing executes here: a stolen scoped token can at
/// most ask. Returns the pending id. Queue is capped and entries
/// expire in 10 minutes, so stale typed text never fires later.
pub fn remote_input_queue(store: &Store, action: &CuaAction) -> Result<String, String> {
    action.validate()?;
    let _lock = frame_lock(store).map_err(|e| e.to_string())?;
    if !remote_stream_live(store) || !remote_paired(store) {
        return Err("Remote session is not live.".into());
    }
    let mut entries = remote_queue_entries(store);
    if entries.len() >= REMOTE_PENDING_CAP {
        return Err("Too many remote inputs waiting for the owner. Wait for a decision.".into());
    }
    let hex: String = crate::store::os_random_bytes(6)
        .iter().map(|b| format!("{b:02x}")).collect();
    let id = format!("in-{hex}");
    let mut entry = serde_json::json!({
        "id": id, "ts_ms": now_ms() as u64, "label": action.label(),
    });
    match action {
        CuaAction::Screenshot => entry["kind"] = "screenshot".into(),
        CuaAction::Click { x, y } => {
            entry["kind"] = "click".into();
            entry["x"] = (*x).into();
            entry["y"] = (*y).into();
        }
        CuaAction::Type { text } => {
            entry["kind"] = "type".into();
            entry["text"] = text.clone().into();
        }
        CuaAction::Key { key } => {
            entry["kind"] = "key".into();
            entry["key"] = key.clone().into();
        }
    }
    entries.push(entry);
    remote_queue_write(store, &entries)?;
    Ok(id)
}

/// Pending remote inputs, labels only (never typed text).
pub fn remote_pending_inputs(store: &Store) -> Vec<RemotePending> {
    // Prune expired under the lock so typed text does not sit in
    // the queue file past its TTL just because nobody decided.
    if let Ok(_lock) = frame_lock(store) {
        let entries = remote_queue_entries(store);
        // Rewrite only when pruning actually dropped a line
        // (regression audit): this poll runs every second in the
        // GUI and used to fsync+rename the queue every time.
        let raw_lines = crate::store::read_file_guarded(
            &remote_input_path(store), 4 * 1024 * 1024)
            .map(|bytes| bytes.split(|b| *b == b'\n')
                .filter(|l| !l.trim_ascii().is_empty()).count())
            .unwrap_or(0);
        if raw_lines != entries.len() {
            let _ = remote_queue_write(store, &entries);
        }
        return entries.iter().map(|v| RemotePending {
            id: v["id"].as_str().unwrap_or_default().to_string(),
            ts_ms: v["ts_ms"].as_u64().unwrap_or(0) as u128,
            label: v["label"].as_str().unwrap_or("input").to_string(),
            preview: match v["kind"].as_str().unwrap_or("") {
                "type" => format!("type: {:?}", v["text"].as_str().unwrap_or("")),
                "key" => format!("key: {}", v["key"].as_str().unwrap_or("")),
                "click" => format!("click at {},{}",
                    v["x"].as_i64().unwrap_or(0), v["y"].as_i64().unwrap_or(0)),
                _ => v["label"].as_str().unwrap_or("input").to_string(),
            },
        }).collect();
    }
    Vec::new()
}

/// Owner decision on one pending remote input. The entry is
/// claimed (removed) under the lock before anything executes, so
/// approve can never run twice (double click, GUI + CLI race);
/// a failed execution is reported, not silently re-queued (typed
/// text must not fire twice). Approve still goes through the
/// computer-use gate: INEEDSPACE_CUA=1 plus driver, audit-logged
/// by label only. Screenshot approve captures and pushes a frame.
pub fn remote_input_decide(store: &Store, id: &str, approve: bool) -> Result<String, String> {
    let action = {
        let _lock = frame_lock(store).map_err(|e| e.to_string())?;
        let mut entries = remote_queue_entries(store);
        let pos = entries.iter().position(|v| v["id"].as_str() == Some(id))
            .ok_or_else(|| format!("No pending remote input '{id}' (expired or already decided)."))?;
        let entry = entries.remove(pos);
        remote_queue_write(store, &entries)?;
        action_from_json(&entry)
            .ok_or_else(|| "Pending remote input was malformed; dropped.".to_string())?
    };
    if !approve {
        return Ok(format!("rejected {}", action.label()));
    }
    // regression: pairing expiry must kill queued input too; a
    // click queued before expiry is not owner intent forever.
    if !remote_paired(store) || !remote_stream_live(store) {
        return Err("Remote session expired or stopped; input dropped, pair again.".into());
    }
    if matches!(action, CuaAction::Screenshot) {
        // Owner-approved screenshot: capture + push as a frame so
        // the viewer actually receives it.
        return match remote_capture_frame(store) {
            Ok(f) => Ok(format!("screenshot approved, frame {} pushed", f.seq)),
            Err(e) => Err(format!("screenshot approved but capture failed: {e}")),
        };
    }
    cua_run(store, &action, true)
        .map(|out| if out.is_empty() { format!("{} done", action.label()) } else { out })
}

/// Back-compat wrapper: queue for the owner (confirmed=false,
/// the API path) or queue+approve in one owner-side call
/// (confirmed=true, local callers only).
pub fn remote_input(store: &Store, action: &CuaAction, confirmed: bool) -> Result<(), String> {
    let id = remote_input_queue(store, action)?;
    if confirmed {
        remote_input_decide(store, &id, true)?;
    }
    Ok(())
}

// ---------- voice engine detection ----------

#[derive(Clone, Debug, PartialEq)]
pub struct VoiceEngine {
    pub kind: String, // stt | tts
    pub name: String,
    pub path: PathBuf,
}

fn on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        for cand in [dir.join(name), dir.join(format!("{name}.exe"))] {
            if cand.is_file() { return Some(cand); }
        }
    }
    None
}

/// Detect real local voice engines the owner already installed.
/// Env-configured commands (INEEDSPACE_STT_CMD/TTS_CMD) win; otherwise
/// known offline engines on PATH. Nothing found = empty, stated plainly
/// by the caller, never a fake engine.
pub fn voice_engines() -> Vec<VoiceEngine> {
    let mut out = Vec::new();
    for (kind, env, names) in [
        ("stt", "INEEDSPACE_STT_CMD", &["whisper-cli", "whisper", "vosk-transcriber"][..]),
        ("tts", "INEEDSPACE_TTS_CMD", &["piper", "espeak-ng", "espeak", "say"][..]),
    ] {
        if let Ok(cmd) = std::env::var(env) {
            let prog = cmd.split_whitespace().next().unwrap_or("").to_string();
            if !prog.is_empty() && (PathBuf::from(&prog).is_file() || on_path(&prog).is_some()) {
                out.push(VoiceEngine { kind: kind.into(), name: prog.clone(), path: PathBuf::from(prog) });
                continue;
            }
        }
        for name in names {
            if let Some(p) = on_path(name) {
                out.push(VoiceEngine { kind: kind.into(), name: name.to_string(), path: p });
                break;
            }
        }
    }
    out
}

pub fn voice_status() -> String {
    let engines = voice_engines();
    let stt = engines.iter().find(|e| e.kind == "stt");
    let tts = engines.iter().find(|e| e.kind == "tts");
    format!(
        "speech-to-text: {}\ntext-to-speech: {}",
        stt.map(|e| format!("{} ({}) detected; set INEEDSPACE_STT_CMD to use it", e.name, e.path.display()))
            .unwrap_or_else(|| "not found. Install whisper.cpp or set INEEDSPACE_STT_CMD.".into()),
        tts.map(|e| format!("{} ({}) detected; set INEEDSPACE_TTS_CMD to use it", e.name, e.path.display()))
            .unwrap_or_else(|| "not found. Install piper or espeak-ng, or set INEEDSPACE_TTS_CMD.".into()),
    )
}

// ---------- voice capture / VAD, screen capture, builtin driver ----------
// Reference behavior: offline voice (16 kHz STT + VAD + TTS) and a
// native computer-use driver with screen capture. This build does not
// bundle models or a driver binary; it detects owner-installed tools
// (ffmpeg/arecord/sox for mic, grim/scrot/import for screen,
// xdotool/ydotool for input), validates what they produce, and fails
// plainly when none is installed. Energy VAD here is honest signal
// trimming, not a neural VAD model.

#[derive(Clone, Debug, PartialEq)]
pub struct WavInfo { pub sample_rate: u32, pub channels: u16, pub bits: u16, pub data_bytes: usize }
impl WavInfo {
    pub fn duration_ms(&self) -> u64 {
        let bytes_per_sec = self.sample_rate as u64 * self.channels as u64 * (self.bits as u64 / 8).max(1);
        if bytes_per_sec == 0 { 0 } else { self.data_bytes as u64 * 1000 / bytes_per_sec }
    }
}

/// Parse a RIFF/WAVE header. Rejects truncated/non-PCM16-or-8 files
/// with a plain reason instead of feeding garbage to an STT engine.
pub fn wav_info(bytes: &[u8]) -> Result<WavInfo, String> {
    if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("Not a WAV file (missing RIFF/WAVE header). Record again or convert to WAV first.".into());
    }
    let mut pos = 12usize;
    let (mut rate, mut ch, mut bits, mut data) = (0u32, 0u16, 0u16, None);
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let size = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
        let body = pos + 8;
        if body + size > bytes.len() && id != b"data" {
            return Err("WAV file is truncated. Record again.".into());
        }
        match id {
            b"fmt " if size >= 16 => {
                let fmt = u16::from_le_bytes(bytes[body..body + 2].try_into().unwrap());
                if fmt != 1 && fmt != 3 { return Err(format!("WAV format {fmt} is not PCM; convert to PCM WAV for transcription.")); }
                ch = u16::from_le_bytes(bytes[body + 2..body + 4].try_into().unwrap());
                rate = u32::from_le_bytes(bytes[body + 4..body + 8].try_into().unwrap());
                bits = u16::from_le_bytes(bytes[body + 14..body + 16].try_into().unwrap());
            }
            b"data" => {
                if rate == 0 { return Err("WAV data chunk before fmt chunk. Re-record.".into()); }
                if data.is_some() { return Err("WAV has multiple data chunks. Re-record.".into()); }
                data = Some(size.min(bytes.len().saturating_sub(body)));
            }
            _ => {}
        }
        pos = body + size + (size % 2);
    }
    match data {
        // Sane ranges only: absurd rate/channels from a corrupt
        // header overflowed VAD header math downstream.
        Some(d) if (8_000..=192_000).contains(&rate) && (1..=8).contains(&ch)
            && matches!(bits, 8 | 16 | 24 | 32) =>
            Ok(WavInfo { sample_rate: rate, channels: ch, bits, data_bytes: d }),
        _ => Err("WAV file has no audio data chunk. Record again.".into()),
    }
}

fn wav_data_offset(bytes: &[u8]) -> Option<usize> {
    let mut pos = 12usize;
    while pos + 8 <= bytes.len() {
        let size = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
        if &bytes[pos..pos + 4] == b"data" { return Some(pos + 8); }
        pos += 8 + size + (size % 2);
    }
    None
}

/// Energy voice-activity trim for PCM16 WAV: drop leading/trailing
/// frames whose RMS is under 2% of full scale, keep 100 ms padding.
/// Returns (trimmed wav bytes, kept_ms). All-silence is an error the
/// caller can show, not an empty transcript.
pub fn vad_trim_wav(bytes: &[u8]) -> Result<(Vec<u8>, u64), String> {
    let info = wav_info(bytes)?;
    if info.bits != 16 { return Err(format!("Voice trim needs 16-bit PCM WAV, this is {}-bit. Re-record at 16-bit.", info.bits)); }
    let off = wav_data_offset(bytes).ok_or("WAV has no data chunk.")?;
    let data = &bytes[off..off + info.data_bytes.min(bytes.len() - off)];
    let frame = (info.channels as usize).max(1) * 2;
    let frames = data.len() / frame;
    let win = (info.sample_rate as usize / 50).max(1); // 20 ms windows
    let loud = |start: usize| -> bool {
        let end = (start + win).min(frames);
        if start >= end { return false; }
        let mut sum = 0f64;
        let ch = (info.channels as usize).max(1);
        for f in start..end {
            for c in 0..ch {
                let off = f * frame + c * 2;
                let s = i16::from_le_bytes(data[off..off + 2].try_into().unwrap()) as f64;
                sum += s * s;
            }
        }
        (sum / ((end - start) * ch) as f64).sqrt() > 655.0
    };
    let mut first = None; let mut last = 0usize;
    let mut w = 0;
    while w < frames { if loud(w) { if first.is_none() { first = Some(w); } last = w + win; } w += win; }
    let first = first.ok_or("Recording is all silence. Check the microphone, then record again.")?;
    let pad = info.sample_rate as usize / 10;
    let start_f = first.saturating_sub(pad);
    let end_f = (last + pad).min(frames);
    let kept = &data[start_f * frame..end_f * frame];
    let mut out = Vec::with_capacity(44 + kept.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&((36 + kept.len()) as u32).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&info.channels.to_le_bytes());
    out.extend_from_slice(&info.sample_rate.to_le_bytes());
    out.extend_from_slice(&(info.sample_rate * info.channels as u32 * 2).to_le_bytes());
    out.extend_from_slice(&(info.channels * 2).to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(kept.len() as u32).to_le_bytes());
    out.extend_from_slice(kept);
    Ok((out, (end_f - start_f) as u64 * 1000 / info.sample_rate.max(1) as u64))
}

/// Mic capture command for the first installed recorder, 16 kHz mono
/// PCM16 (what offline STT engines want). None = nothing installed.
pub fn mic_capture_argv(seconds: u32, out: &std::path::Path) -> Option<Vec<String>> {
    let secs = seconds.clamp(1, 120).to_string();
    let path = out.to_string_lossy().to_string();
    if on_path("ffmpeg").is_some() {
        let input = if cfg!(target_os = "windows") { "audio=default" } else if cfg!(target_os = "macos") { ":0" } else { "default" };
        let fmt = if cfg!(target_os = "windows") { "dshow" } else if cfg!(target_os = "macos") { "avfoundation" } else { "pulse" };
        return Some(vec!["ffmpeg".into(), "-y".into(), "-f".into(), fmt.into(), "-i".into(), input.into(),
            "-t".into(), secs, "-ar".into(), "16000".into(), "-ac".into(), "1".into(), path]);
    }
    if on_path("arecord").is_some() {
        return Some(vec!["arecord".into(), "-q".into(), "-d".into(), secs, "-r".into(), "16000".into(),
            "-c".into(), "1".into(), "-f".into(), "S16_LE".into(), path]);
    }
    if on_path("sox").is_some() {
        return Some(vec!["sox".into(), "-d".into(), "-r".into(), "16000".into(), "-c".into(), "1".into(),
            "-b".into(), "16".into(), path, "trim".into(), "0".into(), secs]);
    }
    None
}

/// Record from the microphone into store/voice/, validate the WAV,
/// VAD-trim silence. `cmd_override` is a full command receiving the
/// output path as last argument (tests + owner wrappers).
pub fn voice_record(store: &Store, seconds: u32, cmd_override: Option<&str>) -> Result<(PathBuf, WavInfo, u64), String> {
    let dir = store.root.join("voice");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    // Real dir + pre-created output (regression): a symlinked
    // voice/ or a planted link at the nonce path redirected
    // the recorder's truncating write outside the data folder.
    match fs::symlink_metadata(&dir) {
        Ok(m) if m.is_dir() && !m.file_type().is_symlink() => {}
        _ => return Err("voice folder is not a real directory, refusing".into()),
    }
    let nonce: String = crate::store::os_random_bytes(4).iter().map(|b| format!("{b:02x}")).collect();
    let raw = dir.join(format!("rec-{}-{nonce}.wav", now_ms()));
    fs::OpenOptions::new().write(true).create_new(true).open(&raw)
        .map_err(|e| e.to_string())?;
    let argv: Vec<String> = match cmd_override.filter(|c| !c.trim().is_empty()) {
        Some(cmd) => { let mut v: Vec<String> = cmd.split_whitespace().map(|s| s.to_string()).collect(); v.push(raw.to_string_lossy().to_string()); v }
        None => mic_capture_argv(seconds, &raw).ok_or(
            "No microphone recorder found. Install ffmpeg (or arecord/sox), or set INEEDSPACE_MIC_CMD to your recorder command.")?,
    };
    // Deadline = recording length + startup/finalize slack: a
    // recorder that never stops must not hold the mic forever.
    let mut tool_cmd = std::process::Command::new(&argv[0]);
    crate::harness::clean_env(&mut tool_cmd);
    tool_cmd.args(&argv[1..]);
    let out = crate::child::run_output(
        &mut tool_cmd,
        &format!("Recorder '{}'", argv[0]), None,
        std::time::Duration::from_secs(seconds.clamp(1, 120) as u64 + 30),
        64 * 1024)?;
    if !out.status.success() {
        return Err(format!("Recorder '{}' exited {}: {}", argv[0], out.status,
            String::from_utf8_lossy(&out.stderr).chars().take(200).collect::<String>()));
    }
    let bytes = crate::store::read_file_guarded(&raw, 64 * 1024 * 1024)
        .map_err(|_| "Recorder produced no file. Check the microphone permission, then retry.".to_string())?;
    let info = wav_info(&bytes)?;
    let (trimmed, kept_ms) = vad_trim_wav(&bytes)?;
    let path = dir.join(format!("voice-{}-{nonce}.wav", now_ms()));
    write_atomic(&path, &trimmed).map_err(|e| e.to_string())?;
    let _ = fs::remove_file(&raw);
    Ok((path, info, kept_ms))
}

/// PNG dimensions from the IHDR chunk; rejects non-PNG captures.
pub fn png_size(bytes: &[u8]) -> Result<(u32, u32), String> {
    if bytes.len() < 24 || &bytes[0..8] != b"\x89PNG\r\n\x1a\n" || &bytes[12..16] != b"IHDR" {
        return Err("Capture is not a PNG image. Check the capture tool output.".into());
    }
    Ok((u32::from_be_bytes(bytes[16..20].try_into().unwrap()),
        u32::from_be_bytes(bytes[20..24].try_into().unwrap())))
}

pub fn screen_capture_argv(out: &std::path::Path) -> Option<Vec<String>> {
    let path = out.to_string_lossy().to_string();
    for (tool, args) in [
        ("grim", vec![path.clone()]),
        ("scrot", vec![path.clone()]),
        ("gnome-screenshot", vec!["-f".into(), path.clone()]),
        ("import", vec!["-window".into(), "root".into(), path.clone()]),
        ("screencapture", vec!["-x".into(), path.clone()]),
    ] {
        if on_path(tool).is_some() {
            let mut v = vec![tool.to_string()]; v.extend(args); return Some(v);
        }
    }
    None
}

/// Capture the screen to store/captures/, validate PNG + size.
/// Owner command override receives the output path as last argument.
pub fn capture_screen(store: &Store, cmd_override: Option<&str>) -> Result<(PathBuf, u32, u32), String> {
    let dir = store.root.join("captures");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    match fs::symlink_metadata(&dir) {
        Ok(m) if m.is_dir() && !m.file_type().is_symlink() => {}
        _ => return Err("captures folder is not a real directory, refusing".into()),
    }
    let nonce: String = crate::store::os_random_bytes(4).iter().map(|b| format!("{b:02x}")).collect();
    let path = dir.join(format!("shot-{}-{nonce}.png", now_ms()));
    fs::OpenOptions::new().write(true).create_new(true).open(&path)
        .map_err(|e| e.to_string())?;
    let argv: Vec<String> = match cmd_override.filter(|c| !c.trim().is_empty()) {
        Some(cmd) => { let mut v: Vec<String> = cmd.split_whitespace().map(|s| s.to_string()).collect(); v.push(path.to_string_lossy().to_string()); v }
        None => screen_capture_argv(&path).ok_or(
            "No screen capture tool found. Install grim/scrot (Linux) or set INEEDSPACE_CAPTURE_CMD to your capture command.")?,
    };
    let mut tool_cmd = std::process::Command::new(&argv[0]);
    crate::harness::clean_env(&mut tool_cmd);
    tool_cmd.args(&argv[1..]);
    let out = crate::child::run_output(
        &mut tool_cmd,
        &format!("Capture tool '{}'", argv[0]), None,
        std::time::Duration::from_secs(30), 64 * 1024)?;
    if !out.status.success() {
        return Err(format!("Capture tool '{}' exited {}: {}", argv[0], out.status,
            String::from_utf8_lossy(&out.stderr).chars().take(200).collect::<String>()));
    }
    let bytes = crate::store::read_file_guarded(&path, 32 * 1024 * 1024)
        .map_err(|_| "Capture tool produced no file.".to_string())?;
    let (w, h) = png_size(&bytes)?;
    if w == 0 || h == 0 { return Err("Capture has zero size. Check display permissions.".into()); }
    Ok((path, w, h))
}

/// Builtin input driver plan for an action, from tools already on the
/// machine. Screenshot is handled by capture_screen, not here.
pub fn driver_argv(action: &CuaAction) -> Option<Vec<String>> {
    if action.validate().is_err() { return None; }
    let xdotool = on_path("xdotool").is_some();
    let ydotool = on_path("ydotool").is_some();
    match action {
        CuaAction::Click { x, y } if xdotool => Some(vec!["xdotool".into(), "mousemove".into(), x.to_string(), y.to_string(), "click".into(), "1".into()]),
        CuaAction::Click { x, y } if ydotool => Some(vec!["ydotool".into(), "mousemove".into(), "--absolute".into(), x.to_string(), y.to_string(), "click".into(), "0xC0".into()]),
        CuaAction::Type { text } if xdotool => Some(vec!["xdotool".into(), "type".into(), "--".into(), text.clone()]),
        CuaAction::Type { text } if ydotool => Some(vec!["ydotool".into(), "type".into(), text.clone()]),
        CuaAction::Key { key } if xdotool => Some(vec!["xdotool".into(), "key".into(), key.clone()]),
        CuaAction::Key { key } if ydotool => Some(vec!["ydotool".into(), "key".into(), key.clone()]),
        _ => None,
    }
}

pub fn driver_status() -> String {
    let mut lines = Vec::new();
    lines.push(format!("mic recorder: {}", mic_capture_argv(1, std::path::Path::new("x.wav"))
        .map(|a| a[0].clone()).unwrap_or_else(|| "not found (install ffmpeg)".into())));
    lines.push(format!("screen capture: {}", screen_capture_argv(std::path::Path::new("x.png"))
        .map(|a| a[0].clone()).unwrap_or_else(|| "not found (install grim/scrot)".into())));
    lines.push(format!("input driver: {}", driver_argv(&CuaAction::Key { key: "Return".into() })
        .map(|a| a[0].clone()).unwrap_or_else(|| "not found (install xdotool/ydotool, or set INEEDSPACE_CUA_CMD)".into())));
    lines.push(voice_status());
    lines.join("\n")
}


// ---------- native file picker (attach) ----------

/// Command that opens the OS file dialog and prints the chosen path.
/// No extra dependency: PowerShell WinForms on Windows, osascript on
/// macOS, zenity/kdialog on Linux. `images` narrows the filter.
pub fn picker_command(os: &str, images: bool) -> Option<(String, Vec<String>)> {
    match os {
        "windows" => {
            let filter = if images {
                "Images|*.png;*.jpg;*.jpeg;*.gif;*.webp|All files|*.*"
            } else {
                "All files|*.*"
            };
            let script = format!(
                "Add-Type -AssemblyName System.Windows.Forms; \
                 $d = New-Object System.Windows.Forms.OpenFileDialog; \
                 $d.Filter = '{filter}'; \
                 if ($d.ShowDialog() -eq 'OK') {{ Write-Output $d.FileName }}"
            );
            Some((
                "powershell".into(),
                vec!["-NoProfile".into(), "-STA".into(), "-Command".into(), script],
            ))
        }
        "macos" => {
            let script = if images {
                "POSIX path of (choose file with prompt \"Attach image\" of type {\"public.image\"})"
            } else {
                "POSIX path of (choose file with prompt \"Attach file\")"
            };
            Some(("osascript".into(), vec!["-e".into(), script.into()]))
        }
        "linux" => {
            if crate::harness::resolve("zenity").is_some() {
                let mut args = vec!["--file-selection".to_string(), "--title=Attach".into()];
                if images {
                    args.push("--file-filter=Images | *.png *.jpg *.jpeg *.gif *.webp".into());
                }
                Some(("zenity".into(), args))
            } else if crate::harness::resolve("kdialog").is_some() {
                Some(("kdialog".into(), vec!["--getopenfilename".into(), ".".into()]))
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Run the picker, blocking. Ok(None) = person cancelled. Call from
/// a worker thread, never the GUI thread.
pub fn pick_file(images: bool) -> Result<Option<String>, String> {
    let os = if cfg!(windows) {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        "linux"
    };
    let (program, args) = picker_command(os, images).ok_or(
        "No file dialog tool found (install zenity). Drag and drop still works.",
    )?;
    // Person-paced dialog, but not forever: an abandoned picker
    // must not leak its worker thread for the app's lifetime.
    let mut picker_cmd = std::process::Command::new(&program);
    crate::harness::clean_env(&mut picker_cmd);
    picker_cmd.args(&args);
    let out = crate::child::run_output(
        &mut picker_cmd,
        &format!("File dialog ({program})"), None,
        std::time::Duration::from_secs(600), 64 * 1024)
        .map_err(|e| format!("{e} Drag and drop still works."))?;
    let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if path.is_empty() {
        return Ok(None);
    }
    Ok(Some(path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn tmp_store() -> Store {
        static N: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!("ins-extras-{}-{}", now_ms(), N.fetch_add(1, Ordering::SeqCst)));
        let _ = fs::remove_dir_all(&p);
        Store::open(p).unwrap()
    }

    #[test]
    fn crm_customers_payments_activity() {
        let store = tmp_store();
        crm_add_customer(&store, "Toko A", "a@example.com", "pro").unwrap();
        crm_record_payment(&store, "Toko A", 2500, "jan").unwrap();
        crm_record_payment(&store, "toko a", 2500, "feb").unwrap();
        crm_activity(&store, "Toko A", "onboarded").unwrap();
        let rows = crm_customers(&store);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1, "a@example.com");
        assert_eq!(rows[0].2, "pro");
        assert_eq!(rows[0].3, 5000);
        assert!(crm_add_customer(&store, " ", "", "").is_err());
        // Blank re-add keeps known fields; a given field updates.
        crm_add_customer(&store, "Toko A", "", "").unwrap();
        crm_add_customer(&store, "Toko A", "", "team").unwrap();
        let rows = crm_customers(&store);
        assert_eq!(rows[0].1, "a@example.com");
        assert_eq!(rows[0].2, "team");
    }

    #[test]
    fn catalog_search_and_install_no_clobber() {
        let store = tmp_store();
        assert!(catalog_search("git").iter().any(|e| e.slug == "git"));
        assert!(catalog_search("gith").iter().any(|e| e.slug == "github"));
        assert!(!catalog_search("gi").iter().any(|e| e.slug == "github"));
        assert_eq!(catalog_search("").len(), catalog().len());
        let path = catalog_install(&store, "fetch").unwrap();
        assert!(path.exists());
        let (ok, bad) = crate::team::plugins(&store);
        assert!(bad.is_empty(), "{bad:?}");
        assert!(ok.iter().any(|p| p.name == "fetch"));
        assert!(catalog_install(&store, "fetch").is_err(), "no clobber");
        assert!(catalog_install(&store, "nope").is_err());
    }

    #[test]
    fn plugin_pin_rewrites_manifest_and_validates() {
        let store = tmp_store();
        catalog_install(&store, "fetch").unwrap(); // uvx mcp-server-fetch
        assert_eq!(plugin_pinned_version("uvx", &["mcp-server-fetch".into()]), None);
        catalog_pin(&store, "fetch", "2025.4.7").unwrap();
        let text = fs::read_to_string(store.root.join("plugins/fetch.json")).unwrap();
        assert!(text.contains("mcp-server-fetch==2025.4.7"), "{text}");
        assert_eq!(
            plugin_pinned_version("uvx", &["mcp-server-fetch==2025.4.7".into()]).as_deref(),
            Some("2025.4.7")
        );
        catalog_install(&store, "filesystem").unwrap(); // npx scoped
        catalog_pin(&store, "filesystem", "2025.8.21").unwrap();
        let text = fs::read_to_string(store.root.join("plugins/filesystem.json")).unwrap();
        assert!(text.contains("@modelcontextprotocol/server-filesystem@2025.8.21"), "{text}");
        assert_eq!(
            plugin_pinned_version("npx", &["-y".into(), "@modelcontextprotocol/server-filesystem@2025.8.21".into()]).as_deref(),
            Some("2025.8.21")
        );
        assert_eq!(
            plugin_pinned_version("npx", &["-y".into(), "@modelcontextprotocol/server-filesystem".into()]),
            None, "scope @ is not a version"
        );
        assert!(catalog_pin(&store, "fetch", "1.0; rm -rf").is_err());
        assert!(catalog_pin(&store, "nope", "1.0.0").is_err());
        assert_eq!(base64_encode(b"hello"), "aGVsbG8=");
        assert_eq!(base64_encode(b"hi"), "aGk=");
    }

    #[test]
    fn remote_pairing_one_time_and_expiry() {
        let store = tmp_store();
        let p = remote_pair_create(&store).unwrap();
        assert_eq!(p.code.len(), 6);
        assert!(!remote_pair_redeem(&store, "000000-wrong"));
        assert!(remote_pair_redeem(&store, &p.code));
        assert!(!remote_pair_redeem(&store, &p.code), "one-time");
        let p2 = remote_pair_create(&store).unwrap();
        assert!(!remote_pair_redeem_at(&store, &p2.code, p2.expires_ms + 1), "expired");
    }

    #[cfg(unix)]
    #[test]
    fn cua_gate_confirm_and_mock_driver() {
        use std::os::unix::fs::PermissionsExt;
        let store = tmp_store();
        let script = store.root.join("mock-cua.sh");
        fs::write(&script, "#!/bin/sh\ncat\necho '{\"ok\":true}'\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let cmd = script.to_str().unwrap();
        // Off: refused even with driver.
        assert!(cua_run_with(&store, &CuaAction::Screenshot, true, false, Some(cmd)).is_err());
        // Click without confirm: refused.
        assert!(cua_run_with(&store, &CuaAction::Click { x: 1, y: 2 }, false, true, Some(cmd)).is_err());
        // Screenshot + confirmed click run against mock, audit logged.
        let out = cua_run_with(&store, &CuaAction::Screenshot, false, true, Some(cmd)).unwrap();
        assert!(out.contains("screenshot"), "{out}");
        let out = cua_run_with(&store, &CuaAction::Type { text: "rahasia".into() }, true, true, Some(cmd)).unwrap();
        assert!(out.contains("rahasia"), "driver received action json");
        let audit = fs::read_to_string(store.root.join("cua-audit.jsonl")).unwrap();
        assert_eq!(audit.lines().count(), 2);
        assert!(!audit.contains("rahasia"), "audit must not store typed text");
    }

    #[test]
    fn catalog_expanded_unique_slugs() {
        let all = catalog();
        assert_eq!(all.len(), 224, "catalog {}", all.len());
        let mut slugs: Vec<&str> = all.iter().map(|e| e.slug.as_str()).collect();
        slugs.sort(); slugs.dedup();
        assert_eq!(slugs.len(), all.len(), "duplicate slug");
        assert!(catalog_search("browser").len() >= 2);
        // Plural query still hits singular keyword, and every entry
        // has a category + a runnable npx arg.
        assert!(catalog_search("files").iter().any(|e| e.slug == "filesystem"));
        // Token search: no substring false positives, multiword AND.
        assert!(!catalog_search("digital").iter().any(|e| e.slug == "git"));
        assert!(catalog_search("google sheets").iter().any(|e| e.slug == "google-sheets"));
        assert!(!catalog_search("google sheets").iter().any(|e| e.slug == "google-drive"));
        assert!(all.iter().all(|e| !e.category.is_empty() && !e.args.is_empty()));
        // regression registry check 2027-01-01: every remaining entry is
        // verified (npm latest declares a bin, or PyPI present).
        // Unverified templates were replaced or removed, not relabeled.
        assert!(all.iter().all(|e| e.verified));
        let fetch = all.iter().find(|e| e.slug == "fetch").unwrap();
        assert_eq!((fetch.command.as_str(), fetch.args[0].as_str()), ("uvx", "mcp-server-fetch"));
        assert!(fetch.verified);
        assert!(all.iter().all(|e| e.slug != "zapier"), "zapier packages declare no bin, still removed");
        assert!(catalog_search("paypal").iter().any(|e| e.slug == "paypal"));
        let cats: std::collections::HashSet<&str> = all.iter().map(|e| e.category.as_str()).collect();
        assert!(cats.len() >= 8, "categories {cats:?}");
    }

    #[test]
    fn remote_streaming_mock_frames_and_input_gate() {
        let store = tmp_store();
        assert!(remote_push_frame(&store, "jpeg", "AA==").is_err(), "not live");
        assert!(remote_stream_start(&store).is_err(), "stream requires paired session");
        let p = remote_pair_create(&store).unwrap();
        assert!(remote_pair_redeem(&store, &p.code));
        remote_stream_start(&store).unwrap();
        let f1 = remote_push_frame(&store, "jpeg", "AA==").unwrap();
        let f2 = remote_push_frame(&store, "jpeg", "BB==").unwrap();
        assert_eq!((f1.seq, f2.seq), (1, 2));
        assert_eq!(remote_frames_since(&store, 1).len(), 1);
        // Queue-only: nothing executes, owner decides on host.
        let id = remote_input_queue(&store, &CuaAction::Type { text: "rahasia".into() }).unwrap();
        let pending = remote_pending_inputs(&store);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].label, "type 7 chars", "label never carries text");
        assert!(pending[0].preview.contains("rahasia"), "owner preview shows exact text");
        // Reject drops it; deciding twice is an error, not a rerun.
        assert!(remote_input_decide(&store, &id, false).unwrap().contains("rejected"));
        assert!(remote_input_decide(&store, &id, true).is_err());
        assert!(remote_pending_inputs(&store).is_empty());
        // Approve goes through the CUA gate (off here): claimed
        // once, error reported, not re-queued for a second fire.
        let id = remote_input_queue(&store, &CuaAction::Click { x: 1, y: 2 }).unwrap();
        let err = remote_input_decide(&store, &id, true).unwrap_err();
        assert!(err.contains("Computer use is off"), "{err}");
        assert!(remote_pending_inputs(&store).is_empty());
        // Expired entries are pruned, never executed stale.
        let id = remote_input_queue(&store, &CuaAction::Key { key: "Enter".into() }).unwrap();
        let path = remote_dir(&store).join("input.jsonl");
        let stale = fs::read_to_string(&path).unwrap()
            .replace(&format!("\"ts_ms\":{}", now_ms() / 1000 * 1000), "\"ts_ms\":1");
        // Rewrite ts to epoch regardless of exact ms value.
        let mut v: serde_json::Value = serde_json::from_str(stale.trim()).unwrap();
        v["ts_ms"] = 1.into();
        fs::write(&path, serde_json::to_string(&v).unwrap() + "\n").unwrap();
        assert!(remote_pending_inputs(&store).is_empty(), "expired pruned");
        assert!(remote_input_decide(&store, &id, true).is_err());
        remote_stream_stop(&store).unwrap();
        assert!(remote_push_frame(&store, "jpeg", "CC==").is_err());
        assert!(remote_frames_since(&store, 0).is_empty(), "stop clears frames");
        assert!(!remote_paired(&store), "stop ends paired session");
        assert!(remote_stream_start(&store).is_err(), "re-pair required after stop");
        // Start clears stale frames from a previous session.
        let p = remote_pair_create(&store).unwrap();
        assert!(remote_pair_redeem(&store, &p.code));
        fs::write(remote_dir(&store).join("frames.jsonl"),
            "{\"seq\":9,\"ts_ms\":1,\"kind\":\"jpeg\",\"data\":\"stale\"}\n").unwrap();
        remote_stream_start(&store).unwrap();
        assert!(remote_frames_since(&store, 0).is_empty(), "start clears stale frames");
        assert_eq!(remote_push_frame(&store, "jpeg", "DD==").unwrap().seq, 1);
        remote_stream_stop(&store).unwrap();
    }

    #[test]
    fn remote_pairing_concurrent_redeem_exactly_one_wins() {
        let store = tmp_store();
        let p = remote_pair_create(&store).unwrap();
        let root = store.root.clone();
        let code = p.code.clone();
        let threads: Vec<_> = (0..8).map(|_| {
            let (root, code) = (root.clone(), code.clone());
            std::thread::spawn(move || {
                let st = Store::open(root).unwrap();
                remote_pair_redeem(&st, &code)
            })
        }).collect();
        let wins = threads.into_iter().map(|t| t.join().unwrap()).filter(|w| *w).count();
        assert_eq!(wins, 1, "exactly one concurrent redeem may succeed");
    }

    #[test]
    fn crm_rejects_negative_payment() {
        let store = tmp_store();
        assert!(crm_record_payment(&store, "Toko A", -100, "x").is_err());
        assert!(crm_record_payment(&store, "", 100, "x").is_err());
    }

    #[test]
    fn voice_status_plain_when_missing_or_present() {
        let s = voice_status();
        assert!(s.contains("speech-to-text:"), "{s}");
        assert!(s.contains("text-to-speech:"), "{s}");
    }

    fn test_wav(samples: &[i16], rate: u32) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&((36 + samples.len() * 2) as u32).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&rate.to_le_bytes());
        out.extend_from_slice(&(rate * 2).to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&((samples.len() * 2) as u32).to_le_bytes());
        for s in samples { out.extend_from_slice(&s.to_le_bytes()); }
        out
    }

    #[test]
    fn wav_parse_and_vad_trim() {
        // 0.5s silence, 0.5s loud, 0.5s silence at 16 kHz.
        let mut samples = vec![0i16; 8000];
        samples.extend(vec![8000i16; 8000]);
        samples.extend(vec![0i16; 8000]);
        let wav = test_wav(&samples, 16000);
        let info = wav_info(&wav).unwrap();
        assert_eq!((info.sample_rate, info.channels, info.duration_ms()), (16000, 1, 1500));
        let (trimmed, kept_ms) = vad_trim_wav(&wav).unwrap();
        assert!(kept_ms >= 500 && kept_ms <= 900, "kept {kept_ms}ms");
        assert!(wav_info(&trimmed).is_ok());
        // All silence and garbage are plain errors, never fake results.
        assert!(vad_trim_wav(&test_wav(&vec![0i16; 16000], 16000)).is_err());
        assert!(wav_info(b"not a wav").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn voice_record_and_capture_with_mock_tools() {
        use std::os::unix::fs::PermissionsExt;
        let store = tmp_store();
        // Mock recorder writes a real WAV (python3) to its last arg.
        let rec = store.root.join("mock-rec.py");
        fs::write(&rec, "import sys,struct\nrate=16000\ns=[0]*4000+[9000]*8000+[0]*4000\ndata=b''.join(struct.pack('<h',x) for x in s)\nopen(sys.argv[-1],'wb').write(b'RIFF'+struct.pack('<I',36+len(data))+b'WAVEfmt '+struct.pack('<IHHIIHH',16,1,1,rate,rate*2,2,16)+b'data'+struct.pack('<I',len(data))+data)\n").unwrap();
        let cmd = format!("python3 {}", rec.display());
        let (path, info, kept) = voice_record(&store, 1, Some(&cmd)).unwrap();
        assert!(path.exists() && info.sample_rate == 16000 && kept >= 400, "kept {kept}");
        // Mock capture writes a minimal PNG header 4x3.
        let cap = store.root.join("mock-cap.py");
        fs::write(&cap, "import sys,struct\nopen(sys.argv[-1],'wb').write(b'\\x89PNG\\r\\n\\x1a\\n'+struct.pack('>I',13)+b'IHDR'+struct.pack('>II',4,3)+b'\\x08\\x02\\x00\\x00\\x00'+b'\\x00'*4)\n").unwrap();
        let cmd = format!("python3 {}", cap.display());
        let (path, w, h) = capture_screen(&store, Some(&cmd)).unwrap();
        assert!(path.exists() && (w, h) == (4, 3));
        assert!(png_size(b"jpeg bytes").is_err());
        let _ = fs::set_permissions(&rec, fs::Permissions::from_mode(0o755));
    }

    #[test]
    fn picker_command_per_os() {
        let (prog, args) = picker_command("windows", true).unwrap();
        assert_eq!(prog, "powershell");
        assert!(args.join(" ").contains("OpenFileDialog"));
        assert!(args.join(" ").contains("*.png"));
        let (prog, args) = picker_command("macos", false).unwrap();
        assert_eq!(prog, "osascript");
        assert!(args.join(" ").contains("choose file"));
        assert!(picker_command("plan9", false).is_none());
    }

    #[test]
    fn driver_status_plain() {
        let s = driver_status();
        assert!(s.contains("mic recorder:") && s.contains("screen capture:") && s.contains("input driver:"), "{s}");
    }

    #[test]
    fn pin_traversal_cua_validation_frame_prune_and_pair_clear() {
        let store = tmp_store();
        // Slug traversal / non-catalog / bad version never write.
        assert!(catalog_pin(&store, "../api-token", "1.0.0").is_err());
        assert!(catalog_pin(&store, "fetch", "-1.0").is_err());
        assert!(catalog_pin(&store, "fetch", "1..0").is_err());
        catalog_install(&store, "fetch").unwrap();
        // Hand-edited non-package command is not pin-rewritten.
        let mp = store.root.join("plugins/fetch.json");
        fs::write(&mp, r#"{"name":"fetch","command":"python3","args":["srv.py"]}"#).unwrap();
        assert!(catalog_pin(&store, "fetch", "1.0.0").is_err());
        assert!(fs::read_to_string(&mp).unwrap().contains("srv.py"));
        // CUA validation.
        assert!(CuaAction::Click { x: -100, y: 5 }.validate().is_err());
        assert!(CuaAction::Type { text: String::new() }.validate().is_err());
        assert!(CuaAction::Key { key: "a b".into() }.validate().is_err());
        assert!(driver_argv(&CuaAction::Click { x: -1, y: 0 }).is_none());
        // Frames: kind/base64 validated, queue pruned, seq monotonic.
        let p = remote_pair_create(&store).unwrap();
        assert!(remote_pair_redeem(&store, &p.code));
        remote_stream_start(&store).unwrap();
        assert!(remote_push_frame(&store, "svg+xml", "aGk=").is_err());
        assert!(remote_push_frame(&store, "png", "not base64!").is_err());
        for _ in 0..130 { remote_push_frame(&store, "png", "aGk=").unwrap(); }
        let frames = remote_frames_since(&store, 0);
        assert_eq!(frames.len(), 120, "retained frames capped");
        assert_eq!(frames.last().unwrap().seq, 130, "seq monotonic across prune");
        // Fresh pairing code revokes frames too.
        let _p2 = remote_pair_create(&store).unwrap();
        assert!(remote_frames_since(&store, 0).is_empty(), "pair create clears stale frames");
        assert!(!remote_paired(&store));
        // Future paired timestamp does not extend the session.
        fs::create_dir_all(remote_dir(&store)).unwrap();
        fs::write(remote_dir(&store).join("paired"), (now_ms() + 999_999_999).to_string()).unwrap();
        assert!(!remote_paired(&store));
        // CRM trim + activity validation + torn line survival.
        crm_add_customer(&store, " Toko B ", " b@example.com ", "pro").unwrap();
        crm_record_payment(&store, "Toko B", 100, "x").unwrap();
        assert!(crm_activity(&store, "Toko B", " ").is_err());
        let rows = crm_customers(&store);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].3, 100);
    }
}
