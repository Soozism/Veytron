# Veytron — تأثیر تغییر زبان Core از Go به Rust

مبنای بررسی: `Gulag_Architecture_Vision_and_Implementation_Specification.md` (۲٬۲۸۵ خط)
نام جدید پروژه: Veytron. وضعیت: هیچ کدی وجود ندارد؛ پروژه در مرحله طراحی است.

## نتیجه کلی

تغییر زبان Core، معماری را عوض نمی‌کند؛ لایه پیاده‌سازی را عوض می‌کند.
تمام Invariantهای بخش ۴۹ سند، مدل مفهومی (Tool / Capability / Provider / Manifest)،
جدایی Lifecycle از Invocation، پروتکل روی سیم، جایگاه اختیاری NATS، مدل Workflow و Agent،
استراتژی ذخیره‌سازی و مرز Client/Server بدون تغییر می‌مانند.

سه تغییر واقعی و مهم:

1. **مدل هم‌زمانی** از goroutine/channel/context به Tokio task و structured concurrency دستی.
2. **In-Process plugin برای شخص ثالث حذف می‌شود**؛ Rust ABI پایدار ندارد.
3. **مرزهای ماژول با crate enforce می‌شوند**؛ قوی‌تر از internal در Go.

## چه چیزهایی تغییر نمی‌کند

- موجودیت‌ها و قراردادها: Runtime, Tool, Agent, Workflow, Capability, Provider, Tool Host, Model, UI Client (بخش ۵ و ۶)
- Capability-based dependency و Resolver و Provider Selection (بخش ۱۲ و ۱۳)
- Lifecycle states و جدایی Health از Lifecycle (بخش ۱۴)
- Tool Protocol و Envelope و Transportهای IPC (بخش ۱۷) — پروتکل روی سیم زبان‌مستقل است
- چهار نوع ارتباط Command/Query/Event/Stream و جایگاه NATS (بخش ۱۸ و ۱۹)
- مدل Graph در Workflow و Agent Loop و Catalog (بخش ۲۱ تا ۲۷)
- Storage split: SQLite / DuckDB / Filesystem / Knowledge (بخش ۳۳)
- مرز Client/Server و UI independence (بخش ۴ و ۳۴)
- فازبندی مفهومی بخش ۴۸

## چه چیزهایی تغییر می‌کند

### ۱. ساختار Repository (بخش ۴۱)

`cmd/` + `internal/*` + `go.mod` به Cargo workspace تبدیل می‌شود.
قواعد Dependency بخش ۴۱٫۱ با مرز crate به‌صورت مکانیکی enforce می‌شوند؛
Tool خارجی اصلاً نمی‌تواند crate داخلی را import کند چون در وابستگی‌اش نیست.

نگاشت پیشنهادی (گروه‌بندی، نه یک crate به ازای هر package):

```text
veytron/
├── crates/
│   ├── veytron-core/      # دامنه خالص: Capability, Descriptor, Lifecycle, Health, errors
│   ├── veytron-protocol/  # Envelope و پیام‌های روی سیم (عمومی)
│   ├── veytron-runtime/   # Registry, Resolver, Provider, Executor, Event Bus, Scheduler
│   ├── veytron-host/      # Process Host و IPC
│   ├── veytron-store/     # SQLite و migration
│   ├── veytron-sdk/       # SDK عمومی توسعه‌دهنده Tool (Rust)
│   ├── veytron-mcp/       # آداپتور MCP (rmcp)
│   └── veytron-cli/       # باینری نهایی: daemon + CLI
├── tools/                 # Toolهای رسمی (هر زبان)
├── ui/desktop/            # Slint client
├── workflows/
├── docs/adr/
└── Cargo.toml             # workspace
```

### ۲. مدل هم‌زمانی — بزرگ‌ترین تغییر طراحی

| Go | Rust |
|---|---|
| goroutine | Tokio task (`tokio::spawn`) |
| channel | `tokio::sync::mpsc` / `broadcast` / `watch` |
| `context.Context` cancellation | `CancellationToken` (tokio-util) |
| `select` | `tokio::select!` |
| WaitGroup | `JoinSet` |
| interface | trait؛ برای چندریختی زمان اجرا `dyn Trait` با `async-trait` یا AFIT |
| map + mutex | مالکیت تک‌نخی یا Actor |

تصمیم معماری جدیدی که در Go لازم نبود: هر زیرسیستم حالت‌مند (Registry, Provider Manager,
Lifecycle) یا Actor است با صف پیام، یا پشت `RwLock` است. پیشنهاد: Actor برای
Provider Manager و Lifecycle (ترتیب رویدادها مهم است)، `RwLock` برای Registry
(خواندن زیاد، نوشتن کم). Event Bus با bounded channel و سیاست Overflow صریح بخش ۲۰ پیاده می‌شود.

قانون طراحی: هسته دامنه (veytron-core) sync و خالص می‌ماند؛ async فقط در لبه‌هاست
(host, messaging, agent, API). این از آلوده شدن همه traitها به async جلوگیری می‌کند.

### ۳. In-Process و Plugin (بخش ۱۰)

در سند Go، In-Process برای ابزارهای کوچک داخلی پیش‌بینی شده بود. در Rust:

- ابزار In-Process فقط ابزار **built-in** است که همراه Core کامپایل می‌شود.
- Plugin شخص ثالث In-Process عملاً وجود ندارد (نبود ABI پایدار).
- مسیر توسعه‌پذیری: Out-of-Process (اصلی) و در آینده WASM (component model).

این محدودیت در عمل با اصل Failure Isolation سند هم‌جهت است، ولی باید در سند صریح شود.

### ۴. Panic Isolation (بخش ۱۵٫۳)

`recover` در Go معادل `catch_unwind` در Rust است، با محدودیت: فقط با `panic = "unwind"`،
و lockهای poisoned باید مدیریت شوند. نتیجه عملی همان است: جایگزین Process Isolation نیست.

### ۵. Process Host و IPC (بخش ۱۶ و ۱۷)

- Spawn و supervision: `tokio::process::Command` به‌جای `os/exec`
- Unix Domain Socket: `tokio::net::UnixListener`
- Named Pipe ویندوز: `tokio::net::windows::named_pipe`
- Framing: `tokio-util` LengthDelimitedCodec یا JSON Lines با محدودیت اندازه
- تفاوت‌های پلتفرمی IPC در Rust صریح‌تر و پرهزینه‌تر از Go است؛ یک لایه Transport انتزاعی لازم است.

### ۶. سیستم تایپ و قراردادها

- Lifecycle و Health stateها enum با انتقال‌های exhaustive می‌شوند؛ انتقال نامعتبر در کامپایل یا با تست state machine رد می‌شود.
- IDها newtype می‌شوند (`ToolId`, `CapabilityId`, `RequestId`)؛ قاطی شدن آن‌ها خطای کامپایل است.
- ورودی/خروجی Capability در مرز سیستم `serde_json::Value` است و با JSON Schema (schemars) validate می‌شود؛ داخل Core تایپ‌دار است.
- خطاها: `thiserror` برای خطای دامنه، `anyhow` فقط در لبه باینری. `errdefs` سند حذف می‌شود.
- Semver با crate `semver` برای Capability/Protocol/Tool version.

### ۷. SDK و MCP (بخش ۴۳)

- SDK اول Rust است (`veytron-sdk`)؛ SDK پایتون بعداً روی همان پروتکل ساخته می‌شود.
- آداپتور MCP با `rmcp` (SDK رسمی Rust) پیاده می‌شود؛ MCP serverهای موجود به‌عنوان Provider وارد Registry می‌شوند.
- قرارداد بومی فقط برای Toolهای long-lived و event-producing می‌ماند.

### ۸. ذخیره‌سازی (بخش ۳۳)

- SQLite: انتخاب بین `rusqlite` (sync، ساده، با `spawn_blocking`) و `sqlx` (async، compile-time checked). پیشنهاد شروع: rusqlite.
- DuckDB: crate رسمی وجود دارد ولی باندل C++ حجم باینری و زمان کامپایل را بالا می‌برد؛ به فاز Analytics موکول شود.
- Migration: `refinery` یا migration دستی نسخه‌بندی‌شده.

### ۹. UI و Slint (بخش ۳۴٫۱)

دلیل جدایی UI از Core در سند، تفاوت زبان Go و Rust بود. با Core راستی آن دلیل حذف می‌شود،
ولی جدایی معماری باید بماند: UI همچنان Client است و از Runtime API استفاده می‌کند.
مزیت جدید: crate مشترک تایپ‌ها بین UI و Core و امکان حالت embedded در آینده، بدون تغییر قرارداد.

### ۱۰. Packaging و Deployment (بخش ۳۸ و ۴۰)

- مزیت: باینری بدون GC، مصرف Idle کمتر، شروع سریع‌تر؛ مناسب Raspberry Pi.
- هزینه: کامپایل کندتر، CI ماتریسی سنگین‌تر (Windows MSVC, Linux gnu/musl, macOS, ARM64).
- ابزار: `cargo-dist` یا `cargo-packager` برای installer و release.
- Cross-compile به ARM64 با `cross` یا target رسمی؛ تست روی سخت‌افزار واقعی Pi همچنان لازم است.

### ۱۱. کیفیت و تست (بخش ۴۶)

Quality Gateهای Go با این‌ها جایگزین می‌شوند:

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --workspace        # یا cargo nextest run
cargo build --release
cargo deny check              # لایسنس و advisory
cargo audit
```

- `go test -race` معادل مستقیم ندارد؛ ایمنی هم‌زمانی از سیستم تایپ می‌آید و برای سناریوهای حساس `loom` قابل استفاده است.
- Performance test بخش ۴۷ با `criterion` برای benchmark و اندازه‌گیری Idle روی Pi.

### ۱۲. اکوسیستم و سرعت توسعه

- انتخاب‌های قفل‌شدنی از روز اول: Tokio, serde, tracing (به‌جای slog), clap, reqwest, async-nats (اختیاری), rmcp.
- سرعت توسعه اولیه کمتر از Go است؛ در عوض قراردادها در کامپایل enforce می‌شوند و refactor امن‌تر است.
- جامعه مشارکت‌کننده Rust برای runtime و system tool قوی است؛ برای Toolهای محصولی، polyglot بودن پروژه این را جبران می‌کند.

## بخش‌های سند که باید بازنویسی شوند

- بخش ۱۰: In-Process فقط built-in؛ حذف plugin شخص ثالث
- بخش ۱۵٫۳: Panic isolation با catch_unwind
- بخش ۳۴٫۱: دلیل جدایی UI از زبان به معماری تغییر می‌کند
- بخش ۳۹: Rust زبان Core؛ Go به‌عنوان زبان Tool ممکن می‌ماند
- بخش ۴۱: ساختار Cargo workspace
- بخش ۴۶: Quality Gateهای Rust
- بخش ۵۱: حذف وضعیت Repository گویی (کدی وجود ندارد)
- بخش ۵۲: ADR انتخاب Rust به‌جای Go؛ ADR مدل هم‌زمانی Actor/RwLock اضافه شود
- نام پروژه در کل سند: Gulag → Veytron

## تصمیم‌های جدیدی که Rust تحمیل می‌کند (ADR لازم)

1. Actor در برابر RwLock برای هر زیرسیستم حالت‌مند
2. async در لبه‌ها، دامنه sync خالص
3. rusqlite در برابر sqlx
4. Framing پروتکل: LengthDelimited در برابر JSON Lines
5. In-Process فقط built-in؛ WASM به‌عنوان مسیر آینده plugin
6. MSRV و سیاست به‌روزرسانی toolchain
