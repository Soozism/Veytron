# تست و کیفیت

**هدف این سند:** سطوح تست، دروازه‌های کیفیت و معیار پذیرش هر تغییر را دقیق و قابل اجرا تعریف می‌کند.
**وضعیت:** Baseline v3.2 — 2026-12-25

## ۱. اصل راهنما

تست بر اساس وظیفه و رویداد واقعی نوشته می‌شود، نه بر اساس ساختار کد.
هر قابلیت وقتی کامل است که رفتار اجرایی، مدیریت خطا، Lifecycle و Shutdown،
تست Unit و در صورت نیاز تست Integration/E2E داشته باشد و سندش با رفتار واقعی یکی باشد.
تست Integration در `crates/<crate>/tests/` و تست چندCrate و E2E در
`veytron-testkit` است؛ `tests/` ریشه Workspace وجود ندارد، چون Cargo اجراش نمی‌کند.

## ۲. دروازه‌های کیفیت اجباری

در هر Pull Request و قبل از هر Release، همه این‌ها باید سبز باشند.
همه فرمان‌های Cargo با `--locked` اجرا می‌شوند تا CI دقیقاً همان
`Cargo.lock` commit‌شده را بسازد، نه نسخه‌ای که همان روز منتشر شده است:

```bash
cargo fmt --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --all-features --locked
cargo build --release --locked
cargo deny check
```

- شکست هر دروازه یعنی توقف Merge؛ استثنا فقط با ثبت دلیل در همان PR مجاز است؛
- ماتریس Feature جداگانه بررسی می‌شود، چون `--all-features` ترکیب‌های
  ناسازگار و کد مرده Feature خاموش را پنهان می‌کند:
  `cargo check --workspace --no-default-features --locked`،
  `cargo check --workspace --all-features --locked` و هر Feature به‌تنهایی
  (`cargo hack check --workspace --each-feature --locked`)؛
- `cargo audit` دروازه هر PR نیست: آسیب‌پذیری جدید در وابستگی دست‌نخورده
  نباید PR نامرتبط را قرمز کند. به‌جای آن job زمان‌بندی‌شده روزانه و job
  روی هر تغییر `Cargo.lock` اجرا می‌شود و شکست آن Issue با اولویت بالا و
  مهلت اصلاح هفت‌روزه برای High و بالاتر می‌سازد؛
- وابستگی جدید بدون بررسی نیاز Native Build، لایسنس و MSRV اضافه نمی‌شود.

## ۳. `deny.toml` تعریف‌شده

`deny.toml` در ریشه مخزن نسخه‌بندی شده و حداقل این‌ها را قفل می‌کند:

- `[licenses]`: فقط Apache-2.0، MIT، BSD-2-Clause، BSD-3-Clause، ISC و
  Unicode-DFS-2016 مجازند؛ لایسنس دیگر یعنی رد، نه هشدار؛
- `[bans]`: نسخه تکراری یک Crate رد می‌شود، مگر استثنای ثبت‌شده با دلیل؛
- `[sources]`: فقط crates.io؛ وابستگی Git و Registry دیگر ممنوع است؛
- `[advisories]`: آسیب‌پذیری شناخته‌شده با شناسه و دلیل و تاریخ انقضای
  استثنا قابل چشم‌پوشی است، چشم‌پوشی بی‌تاریخ ممنوع است.

## ۴. سطوح تست

| سطح | دامنه | نمونه اجباری |
|---|---|---|
| Unit | دامنه خالص در `veytron-core` | انتقال‌های State Machine، Resolver، Policy |
| Integration | Runtime + Store + Host | کشف Manifest، Handshake، اجرای Capability |
| Contract | Protocol و Schema | سازگاری نسخه، Framing، خطاهای نرمال‌شده |
| Property | Resolver و State Machine | بخش ۷ |
| Fuzz | ورودی نامطمئن | بخش ۷ |
| E2E | Daemon + CLI + Tool واقعی | برش عمودی MVP از نصب تا گزارش روزانه و Delegation Agent اصلی به Sub-Agent |
| Agent/Model | Agent Registry، Delegation، Model Gateway با Fake Provider | بخش ۵ و ۹؛ بدون شبکه واقعی و بدون کلید واقعی |
| Chaos | خرابی کنترل‌شده | بخش ۸ |

## ۵. سناریوهای اجباری MVP و تست نام‌دار آن‌ها

هر مورد پذیرش به یک تست نام‌دار گره خورده است؛ مورد بدون تست یعنی انجام‌نشده،
حتی اگر کدش وجود داشته باشد:

| سناریو | تست |
|---|---|
| نصب تمیز و اولین دستور CLI روی هر سه سیستم‌عامل | `e2e_clean_install_first_command` |
| MCP Server موجود از CLI و از Schedule اجرا می‌شود | `e2e_mcp_capability_from_cli_and_schedule` |
| رویداد Activity Tracker بعد از Restart گم نمی‌شود | `e2e_tracker_event_survives_daemon_restart` |
| Workflow گزارش روزانه سر وقت اجرا و ژورنال می‌شود | `e2e_daily_report_workflow_journaled` |
| Capability مخرب بدون Approval اجرا نمی‌شود و در Audit هست | `security_destructive_requires_approval` |
| Tool کرش‌کرده با Backoff برمی‌گردد، بدون Restart Storm | `integration_crashed_tool_backoff_no_storm` |
| لغو اجرای طولانی Process فرزند را واقعاً متوقف می‌کند | `integration_cancel_kills_child_process` |
| Backup روی نصب تمیز Restore و صحت داده بررسی می‌شود | `e2e_backup_restore_clean_install` |
| Panic یک Provider در بیلد Release Daemon را نمی‌کشد | `panic_isolation_release_build` |
| بدون هیچ Agent اصلی، اجرای قطعی (CLI، Schedule، Workflow) کامل کار می‌کند | `e2e_no_main_agent_deterministic_runtime` |
| تعیین و جایگزینی Agent اصلی فقط از کانال تعاملی کاربر با Re-auth سیستم‌عامل و Audit | `security_main_agent_designation_requires_reauth` |
| Agent اصلی درخواست کاربر را می‌گیرد و به یک Sub-Agent با Sub-Budget Delegate می‌کند | `e2e_main_agent_delegates_to_sub_agent` |
| Agent اصلی در دسترس نیست: درخواست صف یا خطای ساختاریافته، Schedule و Workflow سالم | `integration_main_agent_unavailable_queue_or_structured_error` |
| Fallback تعیین‌شده توسط کاربر فقط هنگام در دسترس نبودن Agent اصلی فعال می‌شود | `integration_fallback_agent_only_when_main_unavailable` |
| `llm.chat` روی Provider ابری Fake و Ollama Fake با Routing ثبت‌شده در ژورنال | `e2e_llm_chat_two_providers_routing_recorded` |

## ۶. تست هم‌زمانی، زمان و Flaky

- ایمنی هم‌زمانی از سیستم تایپ می‌آید و معادل مستقیم `go test -race` وجود ندارد؛
- `loom` فقط برای primitive هم‌زمانی دست‌ساز است، مثل byte-credit semaphore
  جریان و shutdown gate، اگر و فقط اگر خودمان نوشته باشیمشان؛ سناریوی سیستمی
  (تحویل Event، Shutdown هم‌زمان با اجرا) با loom مدل نمی‌شود، چون فضای حالت
  آن منفجر می‌شود و نتیجه‌اش اطمینان کاذب است؛
- سناریوهای سیستمی با stress test و ساعت جعلی آزموده می‌شوند: اجرای تکراری
  با seed ثبت‌شده، بار هم‌زمان مشخص و assert روی invariant، نه روی زمان‌بندی؛
- ساعت در تست تزریق‌پذیر است (`Clock` در testkit)؛ تست Scheduler به ساعت
  واقعی وابسته نیست و DST، خواب و بیداری و اجرای از دست‌رفته با ساعت جعلی
  آزموده می‌شوند؛ هر تست زمان‌دار سقف Timeout دارد؛
- تست Flaky حذف فوری نمی‌شود و قرمز ماندنش هم عادی نمی‌شود: قرنطینه می‌شود،
  یعنی `#[ignore]` با لینک Issue، مالک و مهلت حداکثر ۱۴ روزه؛ job شبانه
  تست‌های قرنطینه را اجرا می‌کند و گذشتن مهلت بدون اصلاح، CI را قرمز و
  Issue را escalate می‌کند. حذف تست فقط وقتی مجاز است که رفتار زیر تست
  حذف شده باشد و دلیلش در همان PR ثبت شود.

## ۷. Fuzzing و Property Test

- Fuzzing با `cargo-fuzz` روی هر ورودی نامطمئن اجباری است: decoder مربوط به
  Framing پروتکل بومی، parser مربوط به Manifest و استخراج آرشیو Package
  (Path Traversal، لینک، Zip Bomb)؛ parser عبارت Cron هم هدف چهارم است؛
- Corpus هر هدف در مخزن نگه داشته می‌شود؛ job زمان‌بندی‌شده شبانه روی Linux
  هر هدف را حداقل ۱۰ دقیقه می‌راند و هر Crash به fixture رگرسیون تبدیل می‌شود
  تا در هر PR بدون Fuzzer هم بازتولید شود؛
- Property test با `proptest` برای Resolver (قطعیت: ورودی یکسان، انتخاب
  یکسان؛ Provider ردشده هرگز انتخاب نمی‌شود)، State Machineها (هیچ توالی
  رویدادی به حالت نامعتبر نمی‌رسد)، Framing (round-trip) و Scheduler
  (`next_fire_at` همیشه آینده و یکنواخت) اجباری است؛ seed شکست در مخزن ثبت می‌شود؛
- Property test برای Delegation و Routing مدل هم اجباری است: در هر درخت
  Delegation تصادفی، مجموع Sub-Budgetها هرگز از Budget والد نمی‌گذرد، عمق از
  سقف ۳ رد نمی‌شود، Policy فرزند هرگز از اشتراک Policy والد و خودش شل‌تر
  نیست و Routing مدل با Trait و ورودی یکسان همیشه همان Provider را انتخاب و
  همان دلیل را ثبت می‌کند (Deterministic Routing Recorded)؛
- Fuzzing روی Manifest مربوط به Agent و پاسخ Model Provider هم اعمال می‌شود:
  هر دو ورودی نامطمئن‌اند و پاسخ بدشکل Provider باید خطای نرمال‌شده بدهد، نه
  Panic و نه اجرای Tool ناخواسته.

## ۸. Chaos

| خرابی | رفتار مورد انتظار |
|---|---|
| `kill -9` Daemon وسط نوشتن ژورنال | رکورد intent بدون outcome به وضعیت `unknown` می‌رود، نه موفقیت جعلی |
| دیسک پر هنگام اجرا و Audit | Fail-closed: اجرای دارای Side Effect جدید رد می‌شود، Audit هرگز truncate نمی‌شود |
| دیتابیس خراب (bit flip روی کپی) | تشخیص با integrity check، پیام روشن و مسیر Restore، نه Crash حلقه‌ای |
| پرش ساعت به جلو و عقب | Scheduler شلیک تکراری یا گم‌شدن بی‌صدا ندارد؛ occurrence با شناسه‌اش dedupe می‌شود |
| Crash Tool وسط Stream | اجرای ناتمام `failed`، بقیه اجراهای همان Provider سالم می‌مانند |
| قطع IPC وسط Handshake | session نیمه‌کاره پاک می‌شود و Descriptor جعلی ثبت نمی‌شود |
| Crash یا Timeout Agent اصلی وسط Delegation | Sub-Agentهای در حال اجرا طبق Budget و Deadline خودشان تمام یا لغو می‌شوند، درخواست کاربر خطای ساختاریافته `agent_unavailable` می‌گیرد و Schedule/Workflow قطعی بی‌اثر می‌ماند |
| Model Provider وسط پاسخ Stream قطع می‌شود | اجرا `model_unavailable` یا `failed` ثبت می‌شود، Token مصرف‌شده تا آن لحظه در حساب Principal Chain می‌نشیند و Fallback به Provider دیگر فقط اگر Policy و Pinning اجازه دهند اتفاق می‌افتد |

Chaos روی دیتابیس موجود و Drift‌کرده هم اجرا می‌شود، نه فقط دیتابیس تازه؛
Migration دوبار پشت سر هم اجرا می‌شود و اجرای دوم باید بی‌اثر باشد.

## ۹. تست قرارداد، سازگاری و امنیت

- هر Schema عمومی Fixture معتبر و نامعتبر دارد؛ پیام Protocol با نسخه
  قدیمی‌تر سازگار یا با خطای صریح رد می‌شود، هرگز بی‌صدا تفسیر نمی‌شود؛
- Fixtureهای طلایی Framing در مخزن نگه داشته می‌شوند و تغییر آن‌ها نیازمند ADR است؛
- Tool آزمایشی چندزبانه در CI کشف، Handshake، اجرا و Shutdown می‌شود تا
  استقلال Protocol از Rust اثبات شود؛ toolchain آن‌ها در ماتریس CI pin است:
  Go نسخه 1.24.5 و Python نسخه 3.12.11، با action نسخه‌دار و بدون
  «آخرین نسخه» شناور، وگرنه شکست CI معلوم نیست از کد ماست یا از toolchain آن‌ها.

| تهدید | تست اجباری |
|---|---|
| اجرای بدون Approval | Capability مخرب و صدا زننده Agent رد می‌شود |
| فرار از مسیر مجاز | Tool خارج از Path Grant خواندن/نوشتن نمی‌تواند |
| نشت Secret | خروجی و لاگ Tool اسکن می‌شود و Secret در آن نیست |
| Prompt Injection | متن دستوری در خروجی Tool داده است، نه دستور |
| Package جعلی | امضای نامعتبر در نصب و در بارگذاری رد می‌شود |
| ارتقای Policy توسط Agent | تلاش Agent برای تغییر Policy خودش رد و Audit می‌شود |
| خودتعیینی Agent اصلی | Agent اصلی نمی‌تواند خودش یا Agent دیگری را Agent اصلی کند، Workflow ثبت کند (فقط پیش‌نویس برای تأیید کاربر) یا عمل خودش را Approve کند؛ هر سه رد و Audit می‌شوند |
| چرخه Delegation | A به B و B به A (مستقیم و غیرمستقیم) با `delegation_cycle` رد می‌شود و هیچ اجرایی شروع نمی‌شود |
| عمق و موازی‌سازی Delegation | عمق بیش از ۳ و Delegation موازی بیش از سقف رد می‌شود، بدون مصرف Budget |
| فرسودگی Budget | Sub-Budget بریده‌شده از Budget والد است؛ اتمام Token/هزینه/گام/زمان در هر سطح `budget_exceeded` می‌دهد و والد نمی‌تواند از سقف خودش بیشتر خرج کند |
| شل‌شدن Policy فرزند | Sub-Agent با Capability خارج از اشتراک Policy والد و خودش رد می‌شود، حتی اگر Manifest خودش آن را مجاز بداند |
| Principal Chain | ژورنال هر اجرا زنجیره کامل `user -> main -> sub -> tool` را با Correlation ID دارد و حساب Token/هزینه به همان زنجیره منتسب است |
| Prompt Injection از Sub-Agent | خروجی دستوری Sub-Agent یا Tool برای Agent اصلی داده است، نه دستور؛ دستور تزریق‌شده Capability مخرب را بدون Approval اجرا نمی‌کند |
| نشت Secret مدل | کلید Model Provider در Context، Prompt، خروجی، لاگ و ژورنال نیست؛ اسکن خروجی و Trace آن را پیدا نمی‌کند |
| Pinning محلی مدل | Agent یا Capability با Local-only Pinning هرگز به Provider ابری نمی‌رود، حتی هنگام خرابی Provider محلی؛ نتیجه `model_unavailable` است، نه Fallback خاموش به ابر |
| فرار Agent خارجی از Sandbox | Agent خارجی مثل Tool Sandboxed است و خارج از Path/Network Grant دسترسی ندارد؛ حلقه Agent داخلی هم IO مستقیم ندارد و همه اثرش از Executor می‌گذرد |

## ۱۰. پوشش

- ابزار پوشش `cargo-llvm-cov` است و گزارش آن در هر PR منتشر می‌شود؛
- آستانه عددی خط: `veytron-core` حداقل ۹۰٪، `veytron-runtime` و
  `veytron-sdk` حداقل ۸۵٪، `veytron-cli` حداقل ۷۰٪ و کل Workspace حداقل
  ۸۰٪؛ پایین‌تر از آستانه یعنی شکست دروازه؛
- پوشش خط به‌تنهایی معیار نیست: شاخه‌های خطا و انتقال‌های State Machine
  جداگانه بازبینی می‌شوند و آستانه‌ها ratchet‌اند، یعنی پایین‌آوردنشان
  نیازمند ADR است، نه ویرایش بی‌صدای عدد؛
- هر Bug اصلاح‌شده یک تست Regression دارد که قبل از اصلاح قرمز بوده و
  خواهرهای همان Bug در ماژول‌های همسایه جست‌وجو و آزموده می‌شوند.

## ۱۱. ماتریس CI و MSRV

ماتریس تست دقیقاً ماتریس Release است؛ معماری بدون CI منتشر نمی‌شود:

| سیستم‌عامل | Toolchain | چه چیزی آزموده می‌شود |
|---|---|---|
| Windows x86-64 | MSVC | Named Pipe و ACL، Job Object، AppContainer، نصب MSI |
| Linux x86-64 | GNU | Unix Socket، Landlock، نصب deb |
| Linux ARM64 | GNU | پروفایل Raspberry Pi 4 و بودجه عملکرد |
| macOS Apple Silicon | پیش‌فرض | نصب dmg، Notarization، Keychain |

- job مربوط به MSRV روی Linux x86-64 و با override صریح toolchain اجرا
  می‌شود، چون `rust-toolchain.toml` نسخه توسعه را pin کرده است:
  `RUSTUP_TOOLCHAIN=1.88.0 cargo check --workspace --all-targets --locked`؛
  MSRV روی هر چهار هدف ساخته نمی‌شود؛ هزینه‌اش از فایده‌اش بیشتر است و
  ناسازگاری MSRV معمولاً وابستگی است، نه پلتفرم؛
- تست E2E روی هر سیستم‌عامل حداقل سناریوی نصب و اجرای اول را پوشش می‌دهد؛
- آرتیفکت Release فقط از CI ساخته می‌شود، نه از ماشین توسعه‌دهنده.

## ۱۲. معیار تحویل بدون نقص

تحویل وقتی انجام شده است که همه دروازه‌های بخش ۲ سبز باشند، سناریوهای بخش ۵
با تست نام‌دارشان روی شرایط واقعی کاربر از جمله دیتابیس موجود بررسی شده
باشند، موارد بررسی‌نشده صریح نام برده شوند و سند و رفتار واقعی یکی باشند.
هیچ ادعای «بدون نقص» بدون شواهد گفته نمی‌شود.

## ۱۳. داده و Fixture تست

- Fixtureها در `veytron-testkit/fixtures` و نسخه‌بندی‌شده‌اند و داده واقعی
  کاربر هرگز Fixture نمی‌شود؛ هر Fixture Manifest و Schema و خروجی مورد
  انتظار خودش را دارد و ساختش با اسکریپت بازتولیدپذیر است؛
- تست وابسته به شبکه واقعی در CI ممنوع است و با سرور محلی جایگزین می‌شود؛
- Model Provider در تست همیشه Fake است: `veytron-testkit` Fake Provider
  قطعی و اسکریپت‌پذیر دارد (پاسخ ثابت، Stream، خطا، Timeout، شمارش Token و
  هزینه معلوم و پاسخ دستوری تزریقی) و برای هر دو شکل MVP، یعنی
  OpenAI-compatible ابری و Ollama محلی، Fixture پاسخ واقعیِ ضبط‌شده و
  پاک‌سازی‌شده نگه داشته می‌شود؛ هیچ تستی کلید واقعی یا شبکه واقعی نمی‌خواهد
  و پاسخ مدل واقعی هرگز Assert نمی‌شود، چون قطعی نیست؛
- Agent در تست هم Fake یا حلقه داخلی با مدل Fake است؛ سناریوی پذیرش
  Delegation با همین ترکیب اجرا می‌شود تا رفتار Delegation و Budget و Policy
  بدون وابستگی به کیفیت مدل سنجیده شود.

## اسناد مرتبط

- [مخزن و ساختار Crateها](repository-and-crates.md)
- [مشاهده‌پذیری و عملکرد](observability-and-performance.md)
- [چک‌لیست پذیرش](../10-reference/acceptance-checklist.md)
- [کاتالوگ خطا](../10-reference/error-catalog.md)
- [ماشین‌های حالت](../10-reference/state-machines.md)
- [ADR 0011: Agent اصلی تعیین‌شده توسط کاربر و مدل‌ها به‌عنوان Capability](../09-adr/0011-main-agent-and-model-capabilities.md)
