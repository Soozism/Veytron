# قرارداد Capability

**هدف این سند:** تعریف دقیق Capability به‌عنوان واحد قرارداد عملکردی Veytron؛ شامل شناسه، نسخه، Schema، اثر جانبی، Idempotency، Streaming و خطاها.
**وضعیت:** Baseline v3.2 — 2026-12-25

## ۱. تعریف و جایگاه

Capability یک توانایی قابل صدا زدن با قرارداد مشخص است، نه یک Tool و نه یک Permission.
Tool و Provider پیاده‌سازی‌اند؛ Capability چیزی است که صدا زننده درخواست می‌کند.
صدا زننده از دو بخش جدا تشکیل می‌شود: Principal احرازشده (`user`، `agent`، `workflow-run` یا `tool`) و منبع Trigger (`manual`، `schedule` یا `event`). همه از یک مسیر اجرا عبور می‌کنند و Policy روی Principal و Trigger با هم اعمال می‌شود.
اینکه چه کسی اجازه اجرای یک Capability را دارد، تصمیم لایه Policy است، نه خود قرارداد.

از Baseline v3.2 دو خانواده Capability سیستمی به این قرارداد اضافه می‌شود و هیچ‌کدام استثنای خارج از قرارداد نیستند: `agent.run` که هر Agent ثبت‌شده Provider آن است، و `llm.*` که مدل‌های AI Provider آن‌اند. در Veytron هیچ Agent داخلیِ Core وجود ندارد؛ کاربر چند Agent ثبت می‌کند و حداکثر یکی را Agent اصلی (Main Agent) تعیین می‌کند. Agent اصلی هم فقط یک Principal با Grantهای مشخص است و صدا زدن Agent یا مدل، مثل هر Capability دیگری، از Resolver و Policy و ژورنال عبور می‌کند. نبود هیچ Agent یا مدلی، اجرای قطعی (Deterministic) Runtime را مختل نمی‌کند.

| مفهوم | نقش | مثال |
|---|---|---|
| Capability | قرارداد عملکردی نسخه‌دار | `activity.session.read` |
| Tool | بسته نرم‌افزاری ارائه‌دهنده یک یا چند Capability | `activity-tracker` |
| Provider | پیاده‌سازی اجرایی مشخص یک Capability در یک Tool | `activity-tracker/native` |
| Principal / Trigger | صدا زننده احرازشده و منبع شروع | `user` با Trigger ‏`schedule`؛ `agent` با Trigger ‏`manual` |
| Agent | موجودیت ثبت‌شده با Manifest که Provider ‏`agent.run` است | Agent اصلی تعیین‌شده توسط کاربر، Agent پژوهشی |
| Model Provider | Provider یکی از Capabilityهای `llm.*` | API سازگار با OpenAI، Ollama محلی |

## ۲. شناسه

- قالب: بخش‌های جدا شده با نقطه، حروف کوچک انگلیسی، رقم و `_`؛ دست‌کم دو بخش.
- الگو: `[a-z][a-z0-9_]*(\.[a-z][a-z0-9_]*)+`
- بخش آخر فعل است: `read`, `write`, `delete`, `send`, `start`, `stop`, `list`, `get`, `create`, `update`, `generate`, `run`, `chat`, `embed`, `transcribe`. فهرست فعل‌ها بسته است؛ فعل تازه نیازمند بازبینی قرارداد نام‌گذاری است.
- دو فضای نام سیستمی رزروشده‌اند و قراردادشان را Runtime تعریف می‌کند، نه Tool: ‏`agent.run` و `llm.*` ‏(`llm.chat`، `llm.embed`، `llm.vision`، `llm.transcribe`). هیچ Tool یا Agentای حق تعریف Capability تازه زیر `agent.*` یا `llm.*` یا بازتعریف قرارداد این شناسه‌ها را ندارد؛ فقط می‌تواند برایشان Provider Offer ثبت کند. `llm.vision` تنها استثنای قاعده فعل است، چون نام modality است و قراردادش در بخش ۱۱ ثابت شده است.
- شناسه پس از انتشار عمومی هرگز برای معنای دیگری استفاده نمی‌شود؛ تغییر معنا یعنی شناسه جدید.
- شناسه‌های رزروشده با پیشوند `veytron.` فقط برای Capabilityهای داخلی Runtime‌اند.
- هر Resource در MCP شناسه یکتا می‌گیرد: `mcp.<server>.resource.<name-or-hash>.read`؛ Capability عمومی `resource.read` با URI آزاد وجود ندارد. URI فقط از Allowlist ثبت‌شده همان Resource پذیرفته می‌شود.

نمونه‌های معتبر: `activity.session.read`، `report.daily.generate`، `file.text.read`، `message.send`.

## ۳. نسخه و سازگاری

نسخه Capability از SemVer پیروی می‌کند: `MAJOR.MINOR.PATCH`.

- صدا زننده نسخه را به‌صورت `id@MAJOR` درخواست می‌کند؛ بازه دلخواه (`>=`, `^`, `~`, `*`) وجود ندارد.
- Resolver بالاترین MINOR.PATCH سازگار با همان MAJOR را انتخاب می‌کند.
- افزایش MAJOR یعنی شکست سازگاری: حذف فیلد، تغییر نوع، تغییر معنا، سخت‌تر شدن خطا یا اثر جانبی.
- افزایش MINOR یعنی افزودن سازگار: فیلد اختیاری جدید در خروجی یا ورودی با مقدار پیش‌فرض.
- در MINOR، `side_effect` و `streaming` ثابت می‌مانند؛ `idempotency` فقط می‌تواند سخت‌گیرانه‌تر شود (`non_idempotent` به `keyed` به `idempotent` در جهت امن) و `timeout_ms` فقط می‌تواند بیشتر شود. هر تغییر دیگر MAJOR است.
- افزایش PATCH یعنی اصلاح بدون تغییر قرارداد.
- سازگاری فقط Schema نیست؛ معنا، واحد، بازه مقادیر، اثر جانبی و رفتار خطا هم بخشی از قراردادند.
- اگر هیچ Provider با MAJOR درخواستی نباشد، خطای `incompatible_version` برگردانده می‌شود؛
  Runtime هرگز بی‌صدا به MAJOR دیگری نمی‌رود.

این قاعده عمداً Resolver را از مسئله حل وابستگی ترکیبی دور نگه می‌دارد: انتخاب خطی و قطعی است.

## ۴. فیلدهای قرارداد

| فیلد | نوع | الزامی | توضیح |
|---|---|---|---|
| `id` | string | بله | شناسه طبق بخش ۲ |
| `version` | semver | بله | نسخه قرارداد |
| `title` | string | بله | عنوان انسانی کوتاه، انگلیسی |
| `description` | string | بله | شرح رفتار، نه شرح پیاده‌سازی |
| `input_schema` | JSON Schema | بله | قرارداد ورودی |
| `output_schema` | JSON Schema | بله | قرارداد خروجی موفق |
| `side_effect` | enum | بله | طبق بخش ۵ |
| `idempotency` | enum | بله | طبق بخش ۶ |
| `streaming` | enum | بله | `none` یا `server` یا `bidirectional` |
| `errors` | list | بله | زیرمجموعه کاتالوگ خطای بخش ۸ |
| `timeout_ms` | integer | بله | سقف پیش‌فرض اجرا؛ صدا زننده می‌تواند کمتر بخواهد، نه بیشتر |
| `data_classification` | enum | بله | `public` یا `personal` یا `sensitive` برای ورودی و خروجی؛ مبنای Policy و ارسال به مدل ابری |
| `traits` | object? | خیر | ویژگی‌های اعلامی Offer برای مسیریابی؛ برای `llm.*` و `agent.run` طبق بخش ۱۱ الزامی است و بخشی از قرارداد Offer است، نه ورودی صدا زننده |
| `deprecated` | bool | خیر | پیش‌فرض `false` |
| `replaced_by` | string? | خیر | شناسه و MAJOR جایگزین، مثل `file.text.read@2`؛ الزامی اگر `deprecated` درست باشد |

## ۵. اثر جانبی (Side Effect)

| مقدار | معنا | مثال |
|---|---|---|
| `none` | محاسبه خالص، بدون خواندن وضعیت بیرونی | تبدیل واحد، خلاصه‌سازی متن ورودی |
| `read` | خواندن وضعیت، بدون تغییر | خواندن فایل، فهرست جلسه‌های کاری |
| `write` | تغییر وضعیت محلی برگشت‌پذیر | نوشتن گزارش، ثبت یادداشت |
| `external` | اثر بیرون از ماشین کاربر | ارسال پیام، فراخوانی API ابری |
| `destructive` | حذف یا تغییر برگشت‌ناپذیر | حذف فایل، پاک کردن پایگاه داده |

- اعلام اثر جانبی بخشی از قرارداد است و دروغ گفتن درباره آن نقض قرارداد محسوب می‌شود.
- Policy بر اساس همین کلاس، پیش‌فرض `allow` یا `ask` یا `deny` می‌دهد.
- اگر یک Capability چند اثر دارد، شدیدترین کلاس اعلام می‌شود. ترتیب شدت خطی است: `none` < `read` < `write` < `external` < `destructive`.

## ۶. Idempotency

| مقدار | معنا | رفتار Runtime |
|---|---|---|
| `idempotent` | اجرای تکراری با ورودی یکسان اثر اضافه ندارد | Retry خودکار مجاز است |
| `keyed` | با کلید یکتا امن است | Runtime کلید می‌سازد و در Retry همان را می‌فرستد |
| `non_idempotent` | تکرار ممکن است اثر را دو برابر کند | Retry خودکار ممنوع؛ شکست نامشخص به صدا زننده گزارش می‌شود |

- کلید Idempotency از `run_id + step_id` در Workflow و از UUID تولیدشده توسط Runtime در اجرای مستقیم ساخته می‌شود.
- دامنه کلید مستقل از Provider است: `owner_id + capability_id@MAJOR + key` تا Retry یا Resume روی Provider دیگر اثر دوم نسازد. نگهداری کلید دست‌کم به اندازه نگهداری ژورنال اجرا (پیش‌فرض ۹۰ روز) است.
- کلید تکراری در حال اجرا یعنی انتظار برای نتیجه همان اجرا با همان Deadline؛ کلید یکسان با ورودی متفاوت خطای `conflict` است و اجرا نمی‌شود.
- Provider نوع `keyed` باید نتیجه اجرای اول را برای کلید تکراری برگرداند، نه اینکه دوباره اجرا کند.

## ۷. سطح اعتماد (Trust Tier)

| سطح | منبع | اثر |
|---|---|---|
| `T0` | Built-in همراه Core | فقط Allowlist داخلی؛ بدون IO و شبکه |
| `T1` | Official، امضاشده با کلید پروژه | پیش‌فرض Policy ملایم‌تر |
| `T2` | شخص ثالث امضاشده و Hash پین‌شده | پیش‌فرض Policy سخت‌تر |
| `T3` | بدون امضا یا نصب محلی دستی | یک پله سخت‌گیرانه‌تر از جدول Policy؛ هرگز `deny` را به `ask` تضعیف نمی‌کند |

سطح اعتماد ویژگی Provider Offer است، نه قرارداد Capability؛ Runtime آن را از امضا و منبع نصب تعیین می‌کند و Tool نمی‌تواند سطح خودش را اعلام کند.

## ۸. کاتالوگ خطا

همه Providerها، از جمله آداپتور MCP، خطا را به این کاتالوگ نرمال می‌کنند:

| `kind` | معنا | Retryable |
|---|---|---|
| `invalid_input` | ورودی با Schema یا قاعده دامنه نمی‌خواند | خیر |
| `not_found` | منبع درخواستی وجود ندارد | خیر |
| `permission_denied` | سیستم‌عامل یا سرویس بیرونی اجازه نداد | خیر |
| `policy_denied` | لایه Policy اجرا را رد کرد | خیر |
| `approval_required` | نیازمند تأیید کاربر است و تأیید نیامد | خیر |
| `unavailable` | Provider آماده نیست یا نسخه Protocol پشتیبانی نمی‌شود | بله |
| `timeout` | Deadline گذشت | فقط برای `idempotent` و `keyed` |
| `cancelled` | صدا زننده یا Runtime اجرا را لغو کرد | خیر |
| `conflict` | تعارض وضعیت، مثل ویرایش هم‌زمان | بله، با ورودی تازه |
| `rate_limited` | محدودیت نرخ Provider یا سرویس بیرونی | بله، با Backoff |
| `resource_exhausted` | سقف CPU، حافظه، زمان یا صف پر شد | بله، با تأخیر |
| `incompatible_version` | MAJOR درخواستی موجود نیست | خیر |
| `internal` | خطای پیش‌بینی‌نشده Provider | خیر |
| `agent_unavailable` | Agent مقصد غیرفعال، ناسالم، قرنطینه یا بدون Agent اصلیِ در دسترس است | بله، با تأخیر یا Agent جایگزین تعیین‌شده توسط کاربر |
| `delegation_cycle` | زنجیره واگذاری به Agentای برگشته که در همان زنجیره هست، یا سقف عمق واگذاری (۳) رد شده است | خیر |
| `budget_exceeded` | سقف بودجه Token، هزینه، گام یا زمان Principal یا زیربودجه واگذاری تمام شده است | خیر |
| `model_unavailable` | هیچ Provider ‏`llm.*` با Traitهای درخواستی (از جمله locality) در دسترس نیست | بله، با تأخیر؛ هرگز با شل کردن قید locality |

هر خطا شامل `kind`، `message` انسانی و در صورت وجود `retry_after_ms` است. `retryable` را Runtime از جدول بالا و Idempotency قرارداد مشتق می‌کند؛ Provider آن را اعلام نمی‌کند تا تناقض ساخته نشود. `conflict` هرگز خودکار Retry نمی‌شود، چون نیازمند ورودی تازه است.
پیام خطا هرگز Secret، Token یا مسیر کامل فایل حساس کاربر را در خود ندارد.

## ۹. Schema و واحدها

- Schema از JSON Schema Draft 2020-12 پیروی می‌کند و در مرز Runtime اعتبارسنجی می‌شود؛
  ورودی نامعتبر اصلاً به Provider نمی‌رسد.
- واحدها صریح و SI هستند و در نام فیلد می‌آیند: `duration_ms`، `size_bytes`، `temperature_celsius`.
- زمان همیشه ISO 8601 با Offset است؛ Timestamp بدون منطقه زمانی ممنوع است.
- پول با `amount_minor` عدد صحیح و `currency` کد ISO 4217 بیان می‌شود، هرگز Float نیست.
- داده باینری بزرگ داخل JSON نمی‌آید؛ با Blob Handle و Hash محتوا ارجاع داده می‌شود.
- Blob Handle تصادفی ۱۲۸بیتی است، مالک و خواننده مجاز و انقضای پیش‌فرض ۲۴ ساعته دارد و پس از انقضا یا پایان اجرا حذف می‌شود؛ Handle حدس‌پذیر یا ماندگار ممنوع است.
- خروجی Provider پیش از تحویل به صدا زننده با `output_schema` اعتبارسنجی می‌شود؛ خروجی نامعتبر خطای `internal` منتسب به Provider است و در نرخ سلامت شمرده می‌شود.
- `title` و `description` داده نامعتبرند، نه دستور: سقف طول ۲۰۰ و ۲٬۰۰۰ نویسه، با برچسب منبع وارد Context Agent می‌شوند و برای T2 و T3 هنگام نصب به کاربر نشان داده می‌شوند.
- فیلد ناشناخته در ورودی خطای `invalid_input` است، مگر Schema صریحاً اجازه داده باشد.

## ۱۰. Streaming

- `server`: Provider چند پیام خروجی می‌فرستد و با یک پیام پایانی تمام می‌کند.
- `bidirectional`: هر دو طرف پیام می‌فرستند؛ برای مکالمه و پردازش تعاملی.
- هر Stream یک Handle دارد و Backpressure آن Credit-Based است؛ گیرنده اعتبار می‌دهد،
  فرستنده بدون اعتبار نمی‌فرستد.
- لغو Stream از هر طرف، طرف دیگر را با خطای `cancelled` مطلع می‌کند.
- سقف پیام تکی در پروتکل بومی 16 MiB است؛ بزرگ‌تر از آن فقط با Blob Handle.

## ۱۱. قراردادهای سیستمی: `agent.run` و `llm.*`

### ۱۱.۱ ‏`agent.run@1`

هر Agent ثبت‌شده و فعال، Provider ‏`agent.run@1` است؛ چه با حلقه داخلی Agent ‏(Built-in Agent Loop) اجرا شود و چه Process بیرونی با پروتکل بومی باشد. Process بیرونی Agent دقیقاً مثل Tool در Sandbox اجرا می‌شود و امتیاز اضافه‌ای ندارد.

ورودی:

| فیلد | نوع | الزامی | توضیح |
|---|---|---|---|
| `agent_id` | string | بله | Agent مقصد؛ واگذاری همیشه به Agent مشخص است، نه انتخاب تصادفی از میان Agentها |
| `task` | string | بله | شرح وظیفه؛ داده نامعتبر است، نه دستور سیستمی، و جای System Prompt ثبت‌شده Agent را نمی‌گیرد |
| `context_refs` | list | خیر | ارجاع به Blob، Resource یا رکورد ژورنال با Handle و Hash؛ متن خام بزرگ و هرگز Secret داخل ورودی نمی‌آید |
| `expected_output` | string? | خیر | شرح قالب نتیجه مورد انتظار |
| `budget` | object | بله | زیربودجه این واگذاری: `max_tokens`، `max_cost` ‏(`amount_minor` + `currency`)، `max_steps`، `deadline`؛ از بودجه صدا زننده بریده می‌شود و از سقف Manifest Agent مقصد بیشتر نمی‌شود |
| `depth` | integer | بله | عمق فعلی زنجیره واگذاری؛ Runtime آن را می‌سازد و صدا زننده نمی‌تواند کمش کند |

خروجی موفق: `result` ‏(متن یا ساختار منطبق با `expected_output`)، `artifacts` ‏(فهرست ارجاع Blob با Hash، نه محتوای خام بزرگ)، `usage` ‏(Token، هزینه، تعداد گام و زمان مصرف‌شده) و `run_id` اجرای Agent برای ارجاع ژورنال.

- `side_effect = external` (سقف قرارداد): Agent در طول اجرا فقط Capabilityهای مجموعه مجاز Manifest خودش را صدا می‌زند و هر صدا زدن داخلی جداگانه از Policy و Audit عبور می‌کند؛ تأیید واگذاری، تأیید کنش‌های داخلی نیست و Agent نمی‌تواند کنش خودش را تأیید کند.
- `idempotency = non_idempotent` و `streaming = server` (پیشرفت و نتیجه جزئی)؛ Retry خودکار ممنوع است، چون اجرای دوباره هم هزینه دارد و هم ممکن است اثر داخلی را تکرار کند.
- Policy زیرمجموعه Agent همیشه اشتراک (Intersection) Policy صدا زننده و مجموعه مجاز خودش است و هرگز از صدا زننده شل‌تر نمی‌شود. زنجیره Principal ‏(`user -> main -> sub -> tool`) با Correlation ID در ژورنال ثبت می‌شود.
- سقف عمق واگذاری ۳ و تشخیص چرخه بر اساس `agent_id`های موجود در زنجیره جاری است؛ نقض هر دو خطای `delegation_cycle` است. سقف واگذاری موازی هم در Policy اعمال می‌شود.
- Agent غیرفعال، ناسالم یا قرنطینه خطای `agent_unavailable` و تمام شدن زیربودجه خطای `budget_exceeded` می‌دهد؛ نتیجه جزئی تا لحظه قطع، با `artifacts` موجود برگردانده می‌شود و در ژورنال می‌ماند.

### ۱۱.۲ ‏`llm.*@1`: مدل‌ها به‌عنوان Capability

مدل AI یک Capability است، نه جزء Core. برای هر شناسه می‌تواند چند Provider هم‌زمان ثبت باشد (API ابری سازگار با OpenAI، Ollama یا مدل محلی دیگر) و انتخاب میان آن‌ها کار Resolver است (سند Registry، Catalog و Resolver).

| شناسه | ورودی | خروجی | `streaming` | `idempotency` |
|---|---|---|---|---|
| `llm.chat@1` | `messages` (نقش و محتوا یا `context_refs`)، `tools` اختیاری از Catalog فیلترشده صدا زننده، پارامترهای تولید | `message`، `tool_calls` اختیاری، `finish_reason`، `usage` | `server` | `non_idempotent` |
| `llm.embed@1` | `texts` یا ارجاع Blob، `dimensions` اختیاری | بردارها (بزرگ‌تر از سقف پیام با Blob Handle)، `dimensions`، `usage` | `none` | `idempotent` |
| `llm.vision@1` | ارجاع Blob تصویر، `prompt`، `expected_output` اختیاری | متن یا ساختار استخراج‌شده، `usage` | `server` | `non_idempotent` |
| `llm.transcribe@1` | ارجاع Blob صوت، `language` اختیاری | متن، قطعه‌های زمان‌دار، `usage` | `server` | `non_idempotent` |

- `side_effect = external` سقف قرارداد است، چون Provider ابری داده را بیرون از ماشین می‌فرستد. Provider کاملاً محلی در Offer خود `locality = local` اعلام می‌کند و Policy بر اساس همان Trait تصمیم می‌گیرد؛ قرارداد برای Provider محلی هم عوض نمی‌شود تا جایگزینی ابری بی‌صدا رخ ندهد.
- هر Offer ‏`llm.*` باید Traitهایش را اعلام کند: `context_window_tokens`، modalityهای ورودی و خروجی، هزینه (`amount_minor` به ازای واحد اعلام‌شده و `currency`؛ مدل محلی هزینه صفر)، کلاس تأخیر و `latency_budget_ms`، و `locality` ‏(`local` یا `cloud`) همراه کلاس حریم خصوصی/محل نگهداری داده. Trait اعلام‌نشده یعنی آن Offer برای قیدی که به آن Trait نیاز دارد انتخاب نمی‌شود.
- صدا زننده قید می‌گذارد، مدل انتخاب نمی‌کند: حداقل Context، modality لازم، سقف هزینه، کلاس تأخیر و `local_only`. داده با `data_classification = sensitive` یا قید `local_only` هرگز به Provider ابری نمی‌رود؛ نبود Provider محلی یعنی `model_unavailable`، نه تنزل بی‌صدا به ابر.
- مسیریابی قطعی و ثبت‌شده است: همان Snapshot رجیستری و سلامت و همان قیدها، همان Provider را می‌دهد و Traitهای مبنای انتخاب، مدل و نسخه واقعی Provider، پارامترها و `usage` در ژورنال ثبت می‌شود. خروجی مدل ذاتاً قطعی نیست، حتی با دمای صفر؛ قطعی بودن مربوط به انتخاب Provider است، نه متن تولیدشده.
- کلید API مدل فقط نامش در Manifest می‌آید و مقدارش در OS Keychain است؛ Secret هرگز داخل ورودی، Context، `messages` یا Log نمی‌آید و Provider آن را از کانال احرازشده می‌گیرد.
- هزینه و Token هر صدا زدن به زنجیره Principal نسبت داده می‌شود و از بودجه همان زنجیره کم می‌شود؛ رد شدن سقف یعنی `budget_exceeded` پیش از صدا زدن Provider، نه صورت‌حساب غافلگیرکننده بعد از آن.
- `tool_calls` خروجی مدل فقط درخواست است: Runtime هر کدام را مثل صدا زدن مستقیم Agent، با Policy اشتراکی و تأیید لازم اجرا می‌کند و مدل هیچ مسیر اجرایی مستقیمی ندارد.
- Agent یا به یک مدل مشخص در Manifest خودش Binding دارد یا در زمان اجرا `llm.*` صدا می‌زند؛ هر دو مسیر از همین قرارداد و حسابداری هزینه عبور می‌کنند و Binding، قید `local_only` و Policy را دور نمی‌زند.

## ۱۲. قواعد نویسنده Capability

1. یک Capability یک کار می‌کند؛ ترکیب چند کار، Workflow است نه Capability چاق.
2. نام و شرح، رفتار را می‌گویند، نه ابزار پیاده‌سازی را.
3. هر اثر جانبی و هر خطای قابل پیش‌بینی در قرارداد اعلام می‌شود.
4. قرارداد منتشرشده Immutable است؛ اصلاح یعنی نسخه جدید.
5. مثال ورودی و خروجی معتبر در Manifest اجباری است و در تست سازگاری استفاده می‌شود.

## ۱۳. معیار پذیرش

- [ ] درخواست `id@MAJOR` بدون Provider سازگار، خطای `incompatible_version` می‌دهد و جایگزینی بی‌صدا رخ نمی‌دهد.
- [ ] ورودی نامعتبر پیش از رسیدن به Provider با `invalid_input` رد می‌شود.
- [ ] اجرای تکراری Capability نوع `keyed` با کلید یکسان، اثر دوم ایجاد نمی‌کند.
- [ ] خطای MCP Tool و Tool بومی با `kind` یکسان به صدا زننده می‌رسند.
- [ ] Capability با اثر `destructive` بدون عبور از Policy اجرا نمی‌شود.
- [ ] Stream بدون Credit پیام نمی‌فرستد و لغو آن به هر دو طرف می‌رسد.
- [ ] واگذاری `agent.run` با چرخه یا عمق بیش از ۳ با `delegation_cycle` رد می‌شود و هیچ Agentای شروع نمی‌شود.
- [ ] زیربودجه `agent.run` از بودجه صدا زننده و سقف Manifest مقصد بیشتر نمی‌شود و اتمام آن `budget_exceeded` با نتیجه جزئی ثبت‌شده می‌دهد.
- [ ] درخواست `llm.chat` با `local_only` یا داده `sensitive` هرگز به Provider ابری نمی‌رود؛ نبود مدل محلی `model_unavailable` است.
- [ ] مسیریابی `llm.*` با Snapshot و قید یکسان قطعی است و Traitها، Provider و `usage` در ژورنال ثبت می‌شود.
- [ ] Secret مدل در هیچ ورودی، Context یا Logای دیده نمی‌شود.

## ۱۴. آزمون‌های نام‌دار پذیرش

هر مورد بخش ۱۳ یک تست نام‌دار در CI دارد: `capability_incompatible_major`،
`capability_invalid_input_rejected`، `capability_keyed_duplicate_no_second_effect`،
`capability_error_kind_normalized`، `capability_destructive_requires_policy` و
`capability_stream_credit_and_cancel`، `agent_run_delegation_cycle_rejected`،
`agent_run_budget_capped`، `llm_local_only_never_cloud`، `llm_routing_deterministic_recorded`
و `llm_secret_never_in_context`. مورد بدون تست نام‌دار، پذیرفته‌شده محسوب نمی‌شود.

## اسناد مرتبط

- [Tool، Provider و Manifest](tool-provider-manifest.md)
- [Registry، Catalog و Resolver](registry-catalog-resolver.md)
- [چرخه عمر و سلامت](lifecycle-and-health.md)
- [موتور اجرا](../03-runtime/execution-engine.md)
- [Policy، تأیید و Audit](../03-runtime/policy-approval-audit.md)
