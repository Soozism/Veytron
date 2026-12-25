# Tool، Provider و Manifest

**هدف این سند:** تعریف Tool و Provider و قالب Manifest آن‌ها، Manifest ‏Agent و Provider مدل (`llm.*`)، انواع Host، کشف و نصب، و مرز میان آنچه Tool یا Agent درخواست می‌کند و آنچه کاربر اجازه می‌دهد.
**وضعیت:** Baseline v3.2 — 2026-12-25

## ۱. تعریف‌ها

- **Tool**: بسته نرم‌افزاری نسخه‌دار که یک یا چند Capability ارائه می‌دهد.
- **Provider**: پیاده‌سازی اجرایی یک Capability مشخص در یک Tool مشخص؛ واحد انتخاب Resolver است.
- **Manifest**: فایل اعلامی Tool که Capabilityها، نیازها و محدودیت‌هایش را شرح می‌دهد.
- **Instance**: اجرای زنده یک Provider در یک Host؛ چرخه عمرش را Provider Manager مدیریت می‌کند.
- **Agent**: موجودیت ثبت‌شده با Manifest خودش که Provider ‏`agent.run` است؛ هیچ Agent داخلیِ Core وجود ندارد و کاربر حداکثر یکی از Agentهای ثبت‌شده را Agent اصلی تعیین می‌کند.
- **Model Provider**: Provider یکی از Capabilityهای `llm.*` ‏(`llm.chat`، `llm.embed`، `llm.vision`، `llm.transcribe`) با Traitهای اعلام‌شده برای مسیریابی.

یک Tool می‌تواند چند Provider داشته باشد و یک Capability می‌تواند از چند Tool ارائه شود.
Registry فقط Metadata نگه می‌دارد و هیچ Toolی را خودش اجرا نمی‌کند.

## ۲. انواع Provider و Host

| نوع Provider | Host | کاربرد | وضعیت |
|---|---|---|---|
| `builtin` | In-Process | فقط تبدیل داده خالص | MVP، فقط Allowlist |
| `native` | Process مستقل با پروتکل بومی | Toolهای Long-Lived و Event‌محور | MVP |
| `mcp` | آداپتور MCP با `rmcp` | MCP Serverهای موجود | MVP |
| `wasm` | WASM Component | Plugin سبک و Sandboxed | آینده |
| `remote` | Endpoint دوردست | اجرای روی دستگاه دیگر | آینده، با مدل تهدید جدا |
| `agent_loop` | حلقه داخلی Agent در Runtime | اجرای Agent ثبت‌شده روی `llm.*` و Capabilityهای مجازش | MVP |
| `agent_native` | Process مستقل با پروتکل بومی، در Sandbox Tool | Agent بیرونی کاربر یا شخص ثالث | MVP |
| `model_api` | آداپتور API مدل (ابری سازگار با OpenAI یا Ollama محلی) | Provider ‏`llm.*` | MVP: یک ابری و یک Ollama |

Rust ABI پایدار ندارد؛ بنابراین Plugin شخص ثالث In-Process وجود ندارد و مسیر توسعه‌پذیری
Out-of-Process و MCP است. حلقه داخلی Agent ‏(`agent_loop`) کد شخص ثالث اجرا نمی‌کند: فقط مدل Bindingشده را از مسیر `llm.*` صدا می‌زند و `tool_calls` مدل را به موتور اجرا تحویل می‌دهد تا با Policy اشتراکی اجرا شوند؛ خود حلقه هیچ دسترسی مستقیمی به Tool، فایل یا شبکه ندارد. Agent بیرونی (`agent_native`) دقیقاً مثل Tool بومی Sandbox، Grant و سقف منابع می‌گیرد و امتیاز اضافه‌ای به خاطر Agent بودن ندارد. Built-in جدید نیازمند ADR است و باید همه این شرط‌ها را داشته باشد:
بدون IO، بدون شبکه، قطعی، بدون وضعیت ماندگار، و زمان اجرای زیر ۱۰ میلی‌ثانیه در حالت عادی.

## ۳. حالت چرخه عمر Provider

| حالت | معنا | مثال |
|---|---|---|
| `invocation` | برای هر صدا زدن آماده می‌شود؛ وضعیت بین صدا زدن‌ها ندارد | MCP Tool معمولی |
| `long_lived` | یک‌بار شروع می‌شود و آماده می‌ماند | Activity Tracker |
| `event_source` | علاوه بر پاسخ، Event منتشر می‌کند | ردیاب فعالیت، ناظر فایل |

حالت و نوع Host در سطح هر Provider اعلام می‌شود، نه سطح Tool؛ یک Tool می‌تواند هم Provider ‏`invocation` و هم Provider ‏`event_source` داشته باشد. وابستگی شروع با `depends_on` در سطح Provider اعلام و چرخه آن هنگام ثبت رد می‌شود.
Tool نوع `invocation` حق ندارد برای ماندن، Event جعلی منتشر کند.

## ۴. قالب Manifest

فایل `veytron.toml` در ریشه بسته Tool قرار می‌گیرد:

```toml
[tool]
id = "activity-tracker"
version = "1.2.0"
title = "Activity Tracker"
license = "Apache-2.0"

[[providers]]
id = "activity-tracker/native"
kind = "native"            # builtin | native | mcp
lifecycle = "event_source" # invocation | long_lived | event_source
depends_on = []
command = "bin/activity-tracker"
args = ["--stdio"]
protocol = "veytron/1"     # برای mcp: "mcp" و نسخه در Handshake مذاکره می‌شود

[[providers.capabilities]]
id = "activity.session.read"
version = "1.0.0"
title = "Read work sessions"
description = "Returns recorded work sessions for one local date."
side_effect = "read"
idempotency = "idempotent"
streaming = "none"
timeout_ms = 5000
latency_budget_ms = 2500
data_classification = "personal"
errors = ["invalid_input", "not_found", "unavailable"]
input_schema = "schemas/session-read.input.json"
output_schema = "schemas/session-read.output.json"
example_input = { date = "2026-12-24" }
example_output = { sessions = [] }

[grants]
paths = ["{data}/activity"]        # درخواست، نه اجازه قطعی
network = []                       # دامنه‌های درخواستی؛ خالی یعنی بدون شبکه
secrets = []                       # فقط نام Secret، هرگز مقدار آن

[resources]
cpu_percent_max = 25
memory_mb_max = 256
wall_time_ms_max = 30000

[events]
publishes = ["activity.session.started", "activity.session.ended"]
subscribes = []
```

## ۵. Manifest ‏Agent و Provider مدل

Agent با فایل `veytron-agent.toml` ثبت می‌شود؛ این فایل اعلام است، نه اجازه، و تعیین Agent اصلی در آن نیست:

```toml
[agent]
id = "researcher"
display_name = "Researcher"
kind = "agent_loop"        # agent_loop | agent_native
# برای agent_native: command و args و protocol مثل Provider بومی Tool

[model]
binding = "llm.chat"       # یا provider و model مشخص؛ هر دو از مسیر llm.* و Policy عبور می‌کنند
local_only = false         # true یعنی هرگز Provider ابری، حتی اگر Binding ابری باشد رد می‌شود
min_context_window_tokens = 32000

[prompt]
system_prompt_ref = "prompts/researcher.md"  # ارجاع فایل؛ Hash آن هنگام ثبت پین می‌شود

[capabilities]
allowed = ["activity.session.read@1", "llm.chat@1"]  # مجموعه مجاز؛ بیرون از این فهرست هیچ صدا زدنی ممکن نیست

[budget]
max_tokens_per_run = 200000
max_cost_per_run = { amount_minor = 500, currency = "USD" }
max_steps_per_run = 50
max_wall_time_ms_per_run = 600000
# سقف دوره‌ای اختیاری با همان فیلدها و دوره بازنشانی

[delegation]
can_delegate = true
max_depth = 2              # سقف مطلق سیستم ۳ است؛ مقدار بیشتر رد می‌شود
allowed_delegatees = ["summarizer"]  # خالی یعنی بدون واگذاری، حتی اگر can_delegate درست باشد
max_parallel = 3
```

- فیلدهای الزامی Manifest ‏Agent: `id` یکتا، `display_name`، نوع اجرا، Binding مدل یا قیدهای `llm.*`، ارجاع System Prompt، مجموعه Capability مجاز، سقف‌های بودجه و حقوق واگذاری. نبود هر کدام یعنی ثبت رد می‌شود.
- System Prompt از ارجاع خوانده و Hash آن پین می‌شود؛ تغییر فایل Prompt بدون ثبت دوباره، Agent را `Broken` می‌کند تا کاربر تغییر را ببیند و تأیید کند. متن Prompt دستور سیستمی Agent است و `task` ورودی `agent.run` جای آن را نمی‌گیرد؛ محتوای Tool و Catalog که وارد Context می‌شود داده نامعتبر با برچسب منبع است.
- مجموعه مجاز سقف است، نه تضمین اجرا: Policy صدا زننده و Policy کاربر همچنان اعمال می‌شود و Policy مؤثر Agent اشتراک همه آن‌هاست. گسترش مجموعه مجاز، سقف بودجه یا حقوق واگذاری نیازمند تأیید دوباره کاربر است.
- هیچ فیلدی برای Agent اصلی بودن وجود ندارد و Manifestای که چنین ادعایی کند رد می‌شود؛ `main_agent_id` فقط با اقدام تعاملی کاربر و احراز هویت دوباره سیستم‌عامل نوشته می‌شود (سند Registry، Catalog و Resolver). Agent نمی‌تواند خودش یا دیگری را Agent اصلی کند، Policy را عوض کند یا کنش خودش را تأیید کند.
- Agent بیرونی (`agent_native`) علاوه بر این Manifest، بخش‌های `[grants]` و `[resources]` قالب Tool را هم دارد و با همان قواعد بخش ۶ و Sandbox بخش ۱۰ اجرا می‌شود.

Provider مدل یک Provider معمولی با Manifest ‏Tool است که Capabilityهای `llm.*` عرضه می‌کند و برای هر Offer Traitهایش را اعلام می‌کند:

```toml
[[providers]]
id = "ollama-local/model"
kind = "model_api"
lifecycle = "long_lived"
endpoint = "http://127.0.0.1:11434"  # فقط از Grant شبکه تأییدشده؛ ابری یعنی دامنه مشخص همان API

[[providers.capabilities]]
id = "llm.chat"
version = "1.0.0"
side_effect = "external"
idempotency = "non_idempotent"
streaming = "server"
timeout_ms = 120000
data_classification = "sensitive"
errors = ["invalid_input", "model_unavailable", "rate_limited", "budget_exceeded"]
# input_schema و output_schema و مثال‌ها طبق قرارداد llm.* در سند قرارداد Capability

[providers.capabilities.traits]
model = "llama3.1:8b"
context_window_tokens = 128000
modalities_in = ["text"]
modalities_out = ["text"]
cost_per_1k_tokens = { amount_minor = 0, currency = "USD" }
latency_class = "interactive"
locality = "local"         # local | cloud؛ همراه کلاس حریم خصوصی و محل نگهداری داده
privacy_class = "on_device"
```

- Trait ناقص یعنی Offer برای قید متناظر انتخاب نمی‌شود؛ `locality` دروغ، نقض قرارداد است و Provider ابری هرگز `local` اعلام نمی‌کند. Endpoint محلی روی Loopback هم Grant شبکه صریح می‌خواهد تا مدل «محلی» بی‌صدا به بیرون وصل نشود.
- کلید API مدل فقط نامش در `[grants] secrets` می‌آید و مقدارش در OS Keychain است؛ هرگز در Manifest، Config، Context Agent یا Log نمی‌آید و از کانال IPC احرازشده تحویل Provider می‌شود.
- چند Provider برای یک `llm.*` هم‌زمان مجاز است (مثلاً یک API ابری سازگار با OpenAI و یک Ollama)؛ انتخاب میان آن‌ها مسیریابی قطعی Resolver بر اساس Trait و قید صدا زننده است، نه انتخاب Agent یا مدل.

## ۶. قواعد Manifest

1. Manifest اعلام نیاز است، نه منبع اجازه؛ اجازه واقعی را Policy و کاربر می‌دهند.
2. Secret هرگز در Manifest، Config یا Log نمی‌آید؛ فقط نام آن اعلام می‌شود و مقدار از OS Keychain با نام `veytron/<owner_id>/<tool_id>/<secret_name>` خوانده و از کانال IPC احرازشده یا FD تحویل داده می‌شود، نه Environment. Environment فقط مسیر Legacy با ریسک صریح نشت به فرزندان و `/proc` است.
3. مسیرها نسبی به Placeholderهای شناخته‌شده‌اند: `{data}`، `{config}`، `{cache}`، `{home}`.
   مسیر مطلق دلخواه در Manifest رد می‌شود.
4. شبکه پیش‌فرض بسته است؛ هر دامنه باید جداگانه درخواست و تأیید شود.
5. سقف منابع اجباری است و Runtime آن را با Job Object در Windows و cgroups v2 در Linux اعمال می‌کند.
6. Capability اعلام‌نشده در Manifest قابل صدا زدن نیست، حتی اگر Tool در عمل آن را پیاده کرده باشد.
7. Manifest نامعتبر یعنی Tool نصب نمی‌شود؛ خطا با نام فیلد و دلیل به کاربر گزارش می‌شود.
8. همین قواعد برای Manifest ‏Agent و Provider مدل هم برقرار است: Secret در متن، مسیر مطلق دلخواه، ادعای Agent اصلی بودن، `max_depth` بیش از ۳ یا مجموعه مجاز شامل Capability رزروشده Runtime، ثبت را رد می‌کند.

## ۷. بسته، امضا و نصب

- بسته Tool یک آرشیو با `veytron.toml`، باینری یا نقطه ورود، Schemaها و فایل امضاست.
- امضا با minisign انجام می‌شود و Hash بسته هنگام نصب و هنگام هر بار بارگذاری بررسی می‌شود.
- نصب یعنی: بررسی امضا و Hash، اعتبارسنجی Manifest، ثبت در Registry و نمایش Grantهای درخواستی به کاربر.
- تا وقتی کاربر Grantها را تأیید نکرده، Tool در وضعیت `Registered` می‌ماند و اجرا نمی‌شود.
- به‌روزرسانی Tool نسخه جدید می‌آورد؛ نسخه قبلی تا تأیید سلامت نسخه جدید برای Rollback نگه داشته می‌شود. Grant به نسخه و Hash بسته گره خورده است و نسخه جدید Grant تازه می‌خواهد؛ پوشه داده هر نسخه جدا است و مهاجرت داده صریح و نسخه‌دار انجام می‌شود.
- حذف Tool، داده‌هایش را خودکار پاک نمی‌کند؛ حذف داده تصمیم جداگانه و صریح کاربر است.

سطح اعتماد از امضا و منبع می‌آید: Official امضاشده `T1`، شخص ثالث امضاشده و Hash پین‌شده `T2`،
بدون امضا `T3`. جزئیات در سند قرارداد Capability آمده است.

## ۸. کشف (Discovery)

| منبع | مسیر یا سازوکار | رفتار |
|---|---|---|
| Built-in | همراه Core | در شروع Runtime ثبت می‌شود |
| نصب‌شده توسط کاربر | پوشه Toolهای کاربر در `{data}/tools` | در شروع و هنگام نصب اسکن می‌شود |
| MCP Server پیکربندی‌شده | Config کاربر با فرمان یا URL | ثبت نیازمند تأیید صریح فرمان توسط کاربر است؛ Handshake در Sandbox محدود، بدون Secret و بدون شبکه، و با Hash Pinning فرمان انجام می‌شود |
| توسعه محلی | مسیر صریح با فرمان CLI | فقط با پرچم توسعه و سطح اعتماد `T3` |
| Agent ثبت‌شده توسط کاربر | `veytron-agent.toml` از مسیر صریح کاربر | ثبت و تأیید Grant و Binding؛ Agent اصلی شدن خودکار هرگز |
| Provider مدل پیکربندی‌شده | Config کاربر: Endpoint ابری یا Ollama محلی و نام Secret | Grant شبکه و Secret نیازمند تأیید صریح کاربر |

کشف پویا به معنای اجرای خودکار نیست: کشف فقط ثبت در Registry است و اجرا تابع Policy می‌ماند.
تغییر Manifest روی دیسک بدون نصب مجدد، Tool را به وضعیت نیازمند تأیید دوباره می‌برد.

## ۹. نگاشت MCP به Provider

| مفهوم MCP | نگاشت در Veytron |
|---|---|
| Tool | یک Capability با حالت `invocation` |
| Resource | Capability یکتا به ازای هر Resource با Allowlist دقیق URI |
| Resource Subscription | Event تغییر منبع، اگر Server پشتیبانی کند |
| Prompt | قالب Prompt برای Agent؛ Capability نیست |
| Sampling | پیش‌فرض رد؛ با Policy صریح از مسیر `llm.*` و با همان قید locality، بودجه و حسابداری هزینه زنجیره Principal انجام می‌شود؛ MCP Server مدل انتخاب نمی‌کند و کلید نمی‌بیند |
| Elicitation | درخواست داده از کاربر؛ معادل Approval نیست و جای آن را نمی‌گیرد |
| Session | یک Session به ازای هر Instance؛ Token در OS Keychain |
| خطا، Timeout، لغو | نرمال‌شده به کاتالوگ خطای Veytron |

نسخه‌های پشتیبانی‌شده MCP در سند آداپتور MCP صریح فهرست و در Handshake مذاکره می‌شوند؛
نسخه پشتیبانی‌نشده یعنی Provider در وضعیت `unavailable` است، نه اینکه Runtime حدس بزند.
Annotationهای Server هرگز ورودی تصمیم امنیتی نیستند: پیش‌فرض Provider نامطمئن
`destructive + external + non_idempotent` است و کاهش آن فقط با تأیید کاربر و سابقه اعتماد ممکن است.
سطح اعتماد MCP از منبع فرمان می‌آید: فرمان محلی تأییدشده و Hash پین‌شده `T2`، در غیر این صورت `T3`.

## ۱۰. محیط اجرا و ایزوله‌سازی

- Environment به‌صورت Allowlist ساخته می‌شود؛ متغیرهای کاربر به‌صورت پیش‌فرض عبور نمی‌کنند.
- پوشه کاری Tool داخل `{data}/tools/<id>/<version>` قفل می‌شود (Working-Dir Jail). Canonical کردن مسیر فقط تجربه کاربری است، نه مرز امنیتی؛ مرز واقعی Sandbox سیستم‌عامل است و SDK مرز امنیتی نیست.
- در Windows، AppContainer برای Tool شخص ثالث اجباری است و Job Object فقط سقف منابع است؛ در Linux، Landlock خط پایه است و Namespace و cgroups v2 وقتی در دسترس باشند اضافه می‌شوند. سطح واقعی ایزوله‌سازی در UI و Audit نمایش داده می‌شود و تنزل آن بی‌صدا نیست.
- کشتن Tool یعنی کشتن کل درخت Process آن، نه فقط Process اصلی.
- Process Isolation امنیت کامل نیست؛ به همین دلیل Grant مسیر و شبکه و Policy لایه جدا هستند.

## ۱۱. نسخه‌بندی Tool

- نسخه Tool از SemVer پیروی می‌کند و از نسخه Capabilityهایش مستقل است.
- دو نسخه MAJOR متفاوت از یک Tool می‌توانند هم‌زمان نصب باشند؛ Registry هر دو را نگه می‌دارد.
- Resolver بر اساس قرارداد Capability انتخاب می‌کند، نه صرفاً تازه‌ترین Tool.

## ۱۲. معیار پذیرش

- [ ] Manifest با مسیر مطلق یا Secret در متن، هنگام نصب رد می‌شود.
- [ ] Tool نصب‌شده بدون تأیید Grant اجرا نمی‌شود و در Registry با وضعیت درست دیده می‌شود.
- [ ] بسته با Hash ناسازگار نه نصب می‌شود و نه بارگذاری.
- [ ] MCP Server با نسخه Protocol ناسازگار، Provider `unavailable` می‌سازد و Crash نمی‌کند.
- [ ] MCP Tool بدون اعلام اثر جانبی، با کلاس `destructive + external + non_idempotent` وارد Policy می‌شود (`mcp_untrusted_defaults`).
- [ ] کشتن Tool، هیچ Process فرزندی به جا نمی‌گذارد.
- [ ] Manifest ‏Agent با ادعای Agent اصلی بودن، `max_depth` بیش از ۳ یا بدون سقف بودجه رد می‌شود (`agent_manifest_rejected`).
- [ ] تغییر System Prompt پین‌شده بدون ثبت دوباره، Agent را `Broken` می‌کند و واگذاری به آن `agent_unavailable` می‌دهد (`agent_prompt_hash_pinned`).
- [ ] Provider مدل بدون Trait کامل برای قید متناظر انتخاب نمی‌شود و کلید API در Manifest و Context و Log دیده نمی‌شود (`model_offer_traits_required`).

## ۱۳. موضوع‌های Event و فضای نام

Tool فقط موضوع‌هایی را منتشر می‌کند که در Manifest اعلام کرده است؛ انتشار موضوع اعلام‌نشده
رد و در Audit ثبت می‌شود. فضای نام `veytron.*` رزروشده Runtime است و هیچ Toolی حق انتشار
در آن را ندارد تا Event داخلی مثل درخواست تأیید جعل نشود.

## اسناد مرتبط

- [قرارداد Capability](capability-contract.md)
- [Registry، Catalog و Resolver](registry-catalog-resolver.md)
- [چرخه عمر و سلامت](lifecycle-and-health.md)
- [موتور اجرا](../03-runtime/execution-engine.md)
- [Policy، تأیید و Audit](../03-runtime/policy-approval-audit.md)
