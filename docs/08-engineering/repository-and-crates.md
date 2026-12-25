# مخزن و ساختار Crateها

**هدف این سند:** ساختار Monorepo، مرز Crateها، قواعد Dependency و معیار تفکیک آینده را قفل می‌کند.
**وضعیت:** Baseline v3.2 — 2026-12-25

## ۱. اصل راهنما

شروع با چهار Crate محصول است، نه هشت Crate: `veytron-core`، `veytron-runtime`،
`veytron-sdk` و `veytron-cli`. SDK از روز اول جداست، چون تنها مسیر مجاز Tool
خارجی و قرارداد عمومی با نسخه‌بندی مستقل است؛ پنهان‌کردنش داخل CLI یعنی Tool
خارجی یا به باینری Daemon وابسته می‌شود یا قرارداد را کپی می‌کند. Package پنجم،
`veytron-testkit`، فقط برای تست است و منتشر نمی‌شود.

## ۲. ساختار مخزن

```text
veytron/
├── Cargo.toml                  # Workspace، MSRV، پروفایل‌ها، lintهای مشترک
├── Cargo.lock                  # قفل‌شده و commit‌شده
├── rust-toolchain.toml         # toolchain توسعه، دقیق و pin‌شده
├── deny.toml                   # پیکربندی cargo-deny (بخش ۷)
├── clippy.toml                 # آستانه‌های Clippy (بخش ۷)
├── crates/
│   ├── veytron-core/           # دامنه خالص sync، بدون IO و بدون async (+ tests/)
│   ├── veytron-runtime/        # Registry, Resolver, Executor, Events, Scheduler, Policy،
│   │                           # Agent Registry و Delegation و Model Routing
│   ├── veytron-sdk/            # قرارداد عمومی Tool و Agent خارجی: wire type، framing، client helper
│   ├── veytron-cli/            # lib + bin: daemon و CLI (بخش ۳٫۴) (+ tests/architecture.rs)
│   └── veytron-testkit/        # فقط تست: fakeها (از جمله Model Provider و Agent)،
│                               # harness و fixtures/ (Tool و Agent خارجی Go/Python)
├── tools/activity-tracker/     # اولین Tool بومی long-lived (MVP)، مصرف‌کننده SDK
├── workflows/  schemas/  docs/ # Workflow همراه، JSON Schema عمومی، همین اسناد + ADR
└── packaging/                  # MSI، deb، dmg، اسکریپت امضا و انتشار
```

تست در `tests/` ریشه Workspace قرار نمی‌گیرد: Cargo آن را اجرا نمی‌کند و
تست اجراشده‌ننشده بدتر از نبود تست است، چون پوشش کاذب می‌سازد.
تست Integration هر Crate در `crates/<crate>/tests/` است؛ تست چندCrate و E2E
در `veytron-testkit` به‌صورت تست همان Package زندگی می‌کند و Daemon واقعی را
به‌عنوان Process فرزند بالا می‌آورد.

## ۳. مسئولیت هر Crate

### ۳٫۱ `veytron-core`

- تایپ‌های دامنه (`CapabilityId`، `ToolId`، `ProviderId`، `AgentId`، `RequestId`
  به‌صورت Newtype)، `CapabilityDescriptor`، قرارداد Side Effect و Idempotency؛
- تایپ‌های خالص Agent و مدل: `AgentManifest` (شناسه، نام نمایشی، Model Binding،
  ارجاع System Prompt، مجموعه Capability مجاز، سقف Budget و حقوق Delegation)،
  `PrincipalChain`، `DelegationGrant` و `Budget` (Token، هزینه، گام و زمان) و
  Traitهای خالص Trait مدل (Context، Modality، هزینه، تأخیر، Locality/Privacy Class)
  و قواعد قطعی انتخاب مسیر مدل؛ هیچ‌کدام IO ندارند و تصمیم Policy در Runtime است؛
- State Machineهای Lifecycle و Health و خطاهای دامنه با `thiserror`؛
- هیچ وابستگی به Tokio، فایل‌سیستم، شبکه، SQLite یا Crate دیگر Workspace ندارد.

### ۳٫۲ `veytron-runtime`

- Registry و Snapshot نسخه‌دار، Resolver، Executor و مسیر یکتای اجرا؛
- Event Bus و تحویل Durable/Ephemeral، Scheduler، Policy، Approval و Audit؛
- ماژول `agents`: Agent Registry (ثبت Agentهای معرفی‌شده توسط کاربر و تعیین
  `main_agent_id` و Fallback اختیاری)، Delegation Manager (صدور Sub-Budget
  بریده‌شده از Budget صدا زننده، سقف عمق ۳، تشخیص Cycle و سقف Delegation موازی)
  و ساخت Principal Chain؛ Agent اصلی هیچ مسیر اجرای جداگانه‌ای ندارد و
  `agent.run` مثل هر Capability دیگری از Executor و Policy می‌گذرد؛
- ماژول `models`: Model Gateway و Routing قطعی Capabilityهای `llm.*`
  (`llm.chat`، `llm.embed`، `llm.vision`، `llm.transcribe`) بر اساس Trait اعلام‌شده
  Providerها، با ثبت دلیل انتخاب؛ خود Gateway هیچ اتصال شبکه‌ای نمی‌سازد و
  Provider واقعی پشت Trait بخش ۵ است؛
- Catalog به‌عنوان Read Model مشتق‌شده؛ به `veytron-core` وابسته است و
  زیرساخت را فقط از طریق Traitهای بخش ۵ می‌شناسد.

### ۳٫۳ `veytron-sdk`

- قرارداد عمومی و تنها سطح مجاز Tool و Agent خارجی: wire typeهای پروتکل بومی،
  codec مربوط به Framing، تایپ‌های Manifest مربوط به Tool و Agent و helper اتصال
  و Handshake؛ Agent خارجی Provider مربوط به `agent.run` است (ورودی Task و ارجاع
  Context، خروجی Result و Artifact) و قراردادش همان پروتکل بومی است، نه کانال
  اختصاصی؛ Model Provider در MVP سطح عمومی SDK ندارد و آداپتور داخلی است؛
- به `core` و `runtime` وابسته نیست تا تغییر داخلی Runtime قرارداد عمومی را
  نشکند؛ نگاشت wire به دامنه در CLI است و SemVer مستقل دارد؛
- مرز امنیتی نیست: Tool بدخواه SDK را دور می‌زند، پس Daemon هر ورودی را
  مستقل اعتبارسنجی می‌کند؛ سطح عمومی آن با snapshot تست می‌شود (بخش ۴).

### ۳٫۴ `veytron-cli` — lib + bin

- `src/main.rs` نازک است: parse آرگومان با `clap` و صدا زدن lib؛ منطق در lib است
  تا تست Integration بدون اجرای Process به آن برسد؛
- ماژول‌های lib: `host` (Process Host، IPC، Supervision، محدودیت منابع)،
  `mcp` (آداپتور MCP با `rmcp`)، `store` (SQLite با `rusqlite`، Migration،
  Backup)، `protocol` (سمت سرور پروتکل بومی: session، Handshake و نگاشت
  wire به دامنه، با codec از `veytron-sdk`)، `daemon` و `cli`؛
- ماژول `agent_loop`: حلقه Agent داخلی (Built-in Agent Loop) که تعریف Agent
  ثبت‌شده توسط کاربر را اجرا می‌کند؛ این ماژول کامپوننت Runtime است، نه
  Built-in Capability و نه Agent هسته‌ای از پیش تعیین‌شده: خودش IO مستقیم
  ندارد، مدل را فقط از مسیر `llm.*` و Tool و Sub-Agent را فقط از مسیر Executor
  صدا می‌زند تا Policy و Budget و Audit دور زده نشوند؛
- ماژول `model`: آداپتور Model Providerها (در MVP یک Provider ابری
  OpenAI-compatible و Ollama محلی) پشت Trait مربوط به `ModelProvider`؛ کلید
  فقط از `SecretStore` می‌آید و هرگز وارد Context مدل، Manifest یا لاگ نمی‌شود؛
- سطح عمومی lib محدود است: پیش‌فرض هر آیتم `pub(crate)` است و `lib.rs` فقط
  نقطه‌های ورود Daemon و CLI و تایپ‌های لازم تست را re-export می‌کند؛
- تنها جایی که `anyhow` مجاز است لبه باینری است.

## ۴. قواعد Dependency و اجرای آن‌ها

| از | به | مجاز؟ | دلیل |
|---|---|---|---|
| `veytron-core` | هر Crate دیگر | نه | دامنه خالص و sync می‌ماند |
| `veytron-runtime` | `veytron-core` | بله | تنها وابستگی داخلی Runtime |
| `veytron-runtime` | `host`/`store`/`mcp`/`sdk` | نه | فقط Traitهای بخش ۵ |
| `veytron-sdk` | `core`/`runtime`/`cli` | نه | قرارداد عمومی مستقل |
| `veytron-cli` | `core`، `runtime`، `sdk` | بله | Composition Root |
| Tool خارجی | `core`/`runtime`/`cli` داخلی | نه | فقط `veytron-sdk` و Protocol عمومی |
| Agent/Workflow | Registry داخلی | نه | فقط Runtime API؛ Agent اصلی هم استثنا نیست |
| `agent_loop` | `host`/`store`/`model` مستقیم | نه | فقط Executor و Capabilityهای `llm.*` |
| `model` | `store`/Policy | نه | فقط Trait مربوط به `ModelProvider` و `SecretStore` |
| Agent خارجی | `core`/`runtime`/`cli` داخلی | نه | فقط `veytron-sdk` و Protocol عمومی؛ Sandboxed مثل Tool |
| UI آینده | منطق Runtime | نه | فقط Runtime API نسخه‌دار |

اجرای صادقانه این قواعد دو لایه دارد و هیچ‌کدام «Review» نیست:

1. **بین Crateها compile-enforced است:** گراف Cargo وابستگی ممنوع را اصلاً
   کامپایل نمی‌کند؛ این لایه تضمین واقعی است.
2. **داخل `veytron-cli` کامپایلر چیزی را enforce نمی‌کند:** ماژول‌ها یک Crate‌اند
   و `use` ممنوع به‌راحتی کامپایل می‌شود. پس architecture test در CI اجباری است
   (`crates/veytron-cli/tests/architecture.rs`): فهرست مجاز یال‌های بین ماژول‌ها
   (مثلاً `mcp` به `store` مستقیم نه، `protocol` به `host` نه) به‌صورت داده در
   تست تعریف و `use`های واقعی سورس با آن مقایسه می‌شود؛ یال جدید بدون به‌روزرسانی
   آگاهانه فهرست، CI را قرمز می‌کند. همین تست snapshot سطح عمومی `veytron-sdk`
   و `lib.rs` مربوط به CLI را هم نگه می‌دارد تا گسترش API عمومی بی‌صدا نباشد.

## ۵. Traitهای مرزی

تعریف همه در `veytron-runtime` (مالک قرارداد) و پیاده‌سازی در CLI است:

| Trait | پیاده‌سازی | نقش |
|---|---|---|
| `Store` | `cli::store` | ژورنال، Audit، Offset، Scheduler state؛ facade ناهمگام روی writer actor |
| `Host` | `cli::host` | اجرای Process، IPC، Supervision، محدودیت منابع |
| `Clock` | `cli::daemon` و fake در testkit | زمان دیواری و monotonic؛ تزریق‌پذیر برای تست Scheduler |
| `SecretStore` | `cli::host` | Keychain سیستم‌عامل؛ تحویل Secret از IPC احرازشده، نه env |
| `McpGateway` | `cli::mcp` | کشف و فراخوانی MCP Server؛ خروجی‌اش Provider نامطمئن است |
| `BlobStore` | `cli::store` | خروجی بزرگ گام‌ها و Artifact با ارجاع Handle |
| `IdGenerator` | `cli::daemon` و fake در testkit | شناسه یکتا؛ قطعی در تست |

`Store` sync نیست: `rusqlite` پشت writer actor است و Trait فقط `async fn`
با future از نوع `Send` عرضه می‌کند تا Runtime به جزئیات SQLite گره نخورد.

## ۶. معیار تفکیک آینده

تفکیک ماژول به Crate جدا وقتی انجام می‌شود که **دست‌کم دو تا از سه** شرط برقرار باشد:

1. مرز ماژول حداقل یک Release بدون تغییر معنادار ثابت مانده باشد؛
2. مصرف‌کننده دوم واقعی وجود داشته باشد، مثل UI یا Tool داخلی دوم؛
3. زمان کامپایل یا چرخه وابستگی، هزینه قابل اندازه‌گیری ساخته باشد.

استثنای Crate عمومی: ماژول با مصرف‌کننده بیرونی و قرارداد SemVer
(`protocol` و `sdk`) از این معیار مستثناست و از روز اول جداست، چون هزینه
شکستن قرارداد عمومی بعد از انتشار با هزینه یک Crate قابل مقایسه نیست؛ به
همین دلیل `veytron-sdk` منتظر اثبات مرز نماند. تفکیک بعدی محتمل:
`veytron-host`، بعد `veytron-mcp` و `veytron-store`؛ تفکیک بدون ADR ممنوع است.

در v3.2 برای Agent Loop و Model Gateway **Crate جدیدی ساخته نمی‌شود**: هر دو
مصرف‌کننده داخلی واحد دارند، مرز ماژولشان هنوز یک Release ثابت نمانده و سطح
عمومی ندارند (Agent خارجی از SDK و پروتکل بومی می‌آید و Model Provider آداپتور
داخلی است)، پس هیچ‌کدام از سه شرط بالا برقرار نیست. `agents` و `models` ماژول
`veytron-runtime` و `agent_loop` و `model` ماژول `veytron-cli` می‌مانند و
یال‌های مجازشان در architecture test ثبت می‌شود؛ تفکیک احتمالی آینده
(`veytron-agent` یا `veytron-model`) فقط با برقراری معیار و ADR جدا انجام می‌شود.

## ۷. انتخاب‌های اکوسیستم و آرتیفکت‌های پیکربندی

| حوزه | انتخاب | جایگزین ممنوع بدون ADR |
|---|---|---|
| Async | Tokio | async-std |
| سریال‌سازی | `serde` + `serde_json` | فرمت باینری اختصاصی |
| Schema | `schemars` + JSON Schema | اعتبارسنجی دستی پراکنده |
| خطا | `thiserror` در دامنه، `anyhow` فقط در لبه CLI | `Box<dyn Error>` در API عمومی |
| لاگ و Trace | `tracing` | `println!` در کد محصول |
| CLI | `clap` | پارسر دستی |
| MCP | `rmcp` | پیاده‌سازی دستی پروتکل MCP |
| Model Provider | آداپتور داخلی روی HTTP با TLS سیستم | SDK اختصاصی هر Provider در Core؛ کلید در Config |
| ذخیره‌سازی | `rusqlite` با WAL | ORM سنگین |
| نسخه | `semver` | مقایسه رشته‌ای نسخه |

`deny.toml` و `clippy.toml` آرتیفکت نسخه‌بندی‌شده مخزن‌اند، نه تنظیم محلی:
اولی لایسنس مجاز، ban نسخه تکراری و منبع غیر crates.io را قفل می‌کند
(جزئیات در سند تست) و دومی آستانه‌هایی مثل `cognitive-complexity-threshold` را؛
lintهای مشترک در `[workspace.lints]` است و تغییر هر سه مثل تغییر کد Review می‌شود.

## ۸. قواعد کد

- `#![forbid(unsafe_code)]` در `core`، `runtime` و `sdk`؛ `unsafe` فقط در
  ماژول `host` و با توجیه مکتوب کنار هر بلوک مجاز است.
- هیچ Lockای در طول `await` نگه داشته نمی‌شود؛ Clippy و Review بررسی
  می‌کنند، اما ادعا نمی‌شود کامپایلر آن را تضمین می‌کند.
- هر Tokio task مالک، مسیر Shutdown و `CancellationToken` مشخص دارد و
  Secret هرگز در Manifest، Config، لاگ یا پیام خطا ظاهر نمی‌شود.

## ۹. `owner_id` و `device_id`

هر رکورد داده کاربر از روز اول هر دو ستون را دارد، حتی تک‌کاربره، تا Sync
آینده Migration دردناک نخواهد. پیش‌فرض تک‌کاربره قفل است:
`owner_id = "local-owner"` و `device_id = "local-device"`؛ قبل از فعال‌شدن
Sync یا Remote، `device_id` با UUID هنگام نصب جایگزین و رکوردهای قدیمی در
همان Migration بازنویسی می‌شوند، وگرنه دو دستگاه رکورد هم‌شناسه می‌سازند.
استثناها محدودند: `schema_migrations`، singletonهای پیکربندی سراسری، فهرست
ابطال و Cache کاتالوگ؛ تست Schema در CI جدول جدید بدون این دو ستون را رد می‌کند.

## ۱۰. MSRV، پروفایل Release و Panic

- MSRV برابر **1.88.0** است و در `rust-version` مربوط به `Cargo.toml` اعلام
  می‌شود؛ toolchain توسعه در `rust-toolchain.toml` روی نسخه جدیدتری pin است،
  پس job مربوط به MSRV در CI آن را override می‌کند
  (`RUSTUP_TOOLCHAIN=1.88.0 cargo check --workspace --all-targets --locked`)؛
  بدون override، تست MSRV در واقع toolchain توسعه را می‌سنجد و بی‌معناست.
- ارتقای MSRV یک تغییر Minor است و در Changelog اعلام می‌شود؛ وابستگی‌ای که
  MSRV بالاتر بخواهد بدون ADR وارد نمی‌شود.
- پروفایل Release قفل است: `panic = "unwind"`، `lto = "thin"`،
  `codegen-units = 1`. `panic = "abort"` ممنوع است، چون Panic یک Provider
  داخلی یا یک Task نباید کل Daemon را بکشد؛ مرز هر اجرا و هر Task با
  `catch_unwind` و بررسی `JoinError` بسته می‌شود و اجرا `failed` ثبت می‌شود.
- تست Panic روی بیلد Release هم اجرا می‌شود
  (`cargo test --release --locked -p veytron-cli panic_isolation`)، چون رفتار
  unwind دقیقاً همان چیزی است که پروفایل Release می‌تواند عوض کند.
- پروتکل بومی و Schemaها نسخه مستقل از نسخه محصول دارند؛ سازگاری Capability
  یعنی Major دقیق و بالاترین Minor/Patch سازگار، بدون Range دلخواه.

## ۱۱. شاخه و Commit

- شاخه اصلی همیشه قابل انتشار است و کار روی شاخه کوتاه‌عمر انجام می‌شود؛
  هر Commit یک تغییر منطقی کامل با تست سبز و پیام انگلیسی Conventional است؛
- تغییر قرارداد عمومی بدون به‌روزرسانی سند و Schema مربوطه merge نمی‌شود.

## اسناد مرتبط

- [تست و کیفیت](testing-and-quality.md)
- [مشاهده‌پذیری و عملکرد](observability-and-performance.md)
- [انتشار و اوپن‌سورس](release-and-open-source.md)
- [ADR 0008: چهار Crate از روز اول](../09-adr/0008-three-crates-first.md) — نام فایل
  تاریخی است؛ تصمیم جاری چهار Crate شامل SDK است
- [ADR 0001: هسته Rust](../09-adr/0001-rust-core.md)
- [ADR 0011: Agent اصلی تعیین‌شده توسط کاربر و مدل‌ها به‌عنوان Capability](../09-adr/0011-main-agent-and-model-capabilities.md)
