# ماشین‌های حالت

**هدف این سند:** حالت‌ها و انتقال‌های مجاز Lifecycle، Health، Circuit Breaker، اجرا، اجرای Agent و تعیین Agent اصلی، Workflow، اشتراک Event و تحویل Event را کامل تعریف می‌کند.
**وضعیت:** Baseline v3.2 — 2026-12-25

## ۱. اصل راهنما

جدول‌های این سند کامل‌اند: هر انتقال مجاز در جدول خودش آمده و نبودن یک انتقال
یعنی ممنوع بودن آن. در کد با Enum و تابع انتقال تایپ‌دار پیاده می‌شود؛ حالت
نامعتبر نباید قابل ساخت باشد و هر انتقال با زمان، ماشه و عامل در ژورنال ثبت
می‌شود. جدول‌ها از تعریف‌های کد Generate می‌شوند و تست برابری سند و کد در CI
هر واگرایی را شکست می‌دهد؛ ویرایش دستی جدول بدون تغییر کد (و برعکس) مجاز نیست.

`Degraded` فقط حالت Health است و در Lifecycle وجود ندارد. Provider می‌تواند
هم‌زمان `Running` در Lifecycle و `Degraded`/`Unhealthy` در Health باشد؛
Resolver بر اساس Health انتخاب می‌کند و Health به‌تنهایی Lifecycle را عوض
نمی‌کند، مگر قطع Heartbeat از آستانه بخش ۴ بگذرد (ماشه `Running → Failed`).

## ۲. حالت‌های Lifecycle نمونه Provider

| حالت | معنا |
|---|---|
| `Registered` | Descriptor ثبت شده، نمونه‌ای ساخته نشده است |
| `Created` | نمونه ساخته شده ولی هنوز شروع نشده است |
| `Starting` | Process یا Session در حال راه‌اندازی و Handshake است |
| `Running` | آماده اجرای Capability است |
| `Stopping` | در حال Drain و Shutdown است |
| `Stopped` | متوقف و منابع آزاد شده‌اند؛ نمونه هنوز وجود دارد |
| `Failed` | راه‌اندازی یا اجرا شکست خورد و نیازمند تصمیم است |
| `Quarantined` | به دلیل Crash تکراری یا نقض Policy کنار گذاشته شده است |
| `Uninstalled` | پایانی؛ Package حذف شده و بازگشتی ندارد |

## ۳. انتقال‌های Lifecycle

| از | به | ماشه |
|---|---|---|
| `Registered` | `Created` | ساخت نمونه (اولین درخواست اجرا یا Start دستی) |
| `Created` | `Starting` | شروع نمونه |
| `Created` | `Stopped` | غیرفعال‌سازی پیش از شروع |
| `Starting` | `Running` | Handshake موفق و Health اولیه غیر `Unhealthy` |
| `Starting` | `Failed` | Handshake ناموفق یا Timeout راه‌اندازی |
| `Starting` | `Stopping` | لغو شروع توسط کاربر یا Shutdown Daemon |
| `Running` | `Failed` | Crash قطعی Process یا قطع Heartbeat بیش از آستانه بخش ۴ |
| `Running` | `Stopping` | Stop دستی یا Shutdown Daemon |
| `Running` | `Quarantined` | نقض Policy یا امضا؛ Process کشته و نمونه قرنطینه می‌شود |
| `Stopping` | `Stopped` | Drain کامل یا پایان مهلت و Kill درخت Process |
| `Stopping` | `Failed` | Kill درخت Process هم شکست خورد |
| `Failed` | `Starting` | Restart با Backoff وقتی Circuit Breaker در `HalfOpen` است، یا اقدام دستی کاربر |
| `Failed` | `Stopped` | غیرفعال‌سازی دستی (Disable) |
| `Failed` | `Quarantined` | سقف Crash در پنجره زمانی گذشت (بخش ۵) |
| `Quarantined` | `Stopping` | توقف Process باقی‌مانده پیش از آزادسازی یا حذف |
| `Quarantined` | `Registered` | آزادسازی دستی کاربر پس از بررسی؛ نمونه از بین می‌رود |
| `Stopped` | `Starting` | Restart همان نمونه |
| `Stopped` | `Created` | ساخت دوباره نمونه پس از آزادسازی منابع نمونه قبلی |
| `Stopped` | `Registered` | حذف نمونه و بازگشت به حالت ثبت‌شده |
| `Registered`/`Created`/`Stopped`/`Failed`/`Quarantined` | `Uninstalled` | حذف Package از هر حالت غیرفعال |

- `Uninstalled` پایانی است و انتقال خروجی ندارد؛ نصب دوباره یعنی `Registered`
  تازه با Grant و تأیید تازه؛ `Quarantined` هرگز خودکار آزاد نمی‌شود؛
- هر Restart شمارنده و Backoff نمایی با سقف دارد و Circuit Breaker مهارش می‌کند.

## ۴. Health

Heartbeat هر ۵ ثانیه است. نرخ خطا روی ۲۰ اجرای اخیرِ منتسب به Provider سنجیده
می‌شود (حداقل ۱۰ نمونه)؛ خطای صدا زننده (`invalid_input`، `policy_denied`،
`cancelled`، رد Approval) شمرده نمی‌شود. تأخیر فقط با `expected_latency_ms` در Manifest سنجیده می‌شود.

| حالت | شرط | اثر بر Resolver |
|---|---|---|
| `Unknown` | هنوز داده کافی نیست (کمتر از ۱۰ نمونه و Heartbeat اول نیامده) | فقط برای اولین اجرا مجاز است |
| `Healthy` | Heartbeat منظم، نرخ خطا زیر ۱۰٪، p95 تأخیر حداکثر ۱٫۵ برابر `expected_latency_ms` | امتیاز کامل |
| `Degraded` | ۲ Heartbeat پیاپی گم شد (۱۰ ثانیه)، یا نرخ خطا ۲۰٪ تا ۵۰٪، یا p95 تأخیر بیش از ۲ برابر `expected_latency_ms` و دست‌کم ۱ ثانیه بالاتر از آن | امتیاز کمتر، انتخاب جایگزین مقدم است |
| `Unhealthy` | ۴ Heartbeat پیاپی گم شد (۲۰ ثانیه) یا نرخ خطا ۵۰٪ و بالاتر | از انتخاب حذف می‌شود |

| از | به | ماشه |
|---|---|---|
| `Unknown` | `Healthy` | Heartbeat اول و نرخ خطای زیر ۱۰٪ |
| `Unknown` | `Degraded` | شرط `Degraded` پیش از کامل شدن نمونه‌ها |
| `Unknown` | `Unhealthy` | ۴ Heartbeat پیاپی گم شد |
| `Healthy` | `Degraded` | شرط ورود `Degraded` |
| `Healthy` | `Unhealthy` | شرط ورود `Unhealthy` |
| `Degraded` | `Healthy` | نرخ خطا زیر ۱۰٪ (ورود ۲۰٪ بود) و ۳ اجرای موفق پیاپی و Heartbeat منظم؛ Hysteresis ضد نوسان |
| `Degraded` | `Unhealthy` | شرط ورود `Unhealthy` |
| `Unhealthy` | `Degraded` | یک Probe موفق یا بازگشت Heartbeat؛ مستقیم به `Healthy` نمی‌رود |
| هر حالت | `Unknown` | Restart نمونه؛ شمارنده‌های Health صفر می‌شوند |


## ۵. Circuit Breaker

| از | به | ماشه |
|---|---|---|
| `Closed` | `Open` | ۵ Crash یا خطای منتسب به Provider در ۶۰ ثانیه |
| `Open` | `HalfOpen` | پایان دوره خنک‌شدن ۳۰ ثانیه‌ای |
| `HalfOpen` | `Closed` | Probe یا اجرای آزمایشی موفق |
| `HalfOpen` | `Open` | Probe ناموفق؛ دوره خنک‌شدن دو برابر می‌شود (سقف ۱۰ دقیقه) |

در `Open` اجرا با `circuit_open` رد می‌شود و Lifecycle در `Failed` می‌ماند؛
`Failed → Starting` خودکار فقط در `HalfOpen` و برای یک Probe است. سه بار
`Open` شدن در ۱۰ دقیقه ماشه `Failed → Quarantined` است.

## ۶. چرخه یک اجرا

Deadline پیش‌فرض فراخوانی ۶۰ ثانیه است؛ انتظار `AwaitingApproval` در آن شمرده نمی‌شود، ولی انتظار Elicitation شمرده می‌شود.

| از | به | ماشه |
|---|---|---|
| `Requested` | `Resolving` | ثبت درخواست و ساخت `correlation_id` |
| `Resolving` | `PolicyCheck` | Provider انتخاب شد |
| `Resolving` | `Failed` | `capability_not_found` یا هیچ Provider سالمی نیست |
| `PolicyCheck` | `AwaitingApproval` | Policy برابر `ask` است |
| `PolicyCheck` | `Queued` | Policy برابر `allow` است |
| `PolicyCheck` | `Denied` | Policy برابر `deny` است |
| `AwaitingApproval` | `Queued` | تأیید کاربر، گره‌خورده به Hash درخواست |
| `AwaitingApproval` | `Denied` | رد کاربر |
| `AwaitingApproval` | `Expired` | مهلت Approval گذشت |
| `AwaitingApproval` | `Cancelled` | لغو توسط صدا زننده در انتظار تأیید |
| `Queued` | `ProviderStarting` | نوبت اجرا رسید و Provider در `Running` نیست |
| `Queued` | `Running` | نوبت اجرا رسید و Provider آماده است |
| `Queued` | `Cancelled` | لغو در صف |
| `Queued` | `TimedOut` | Deadline در صف منقضی شد؛ اجرا هرگز شروع نشد |
| `ProviderStarting` | `Running` | Provider به `Running` رسید |
| `ProviderStarting` | `Failed` | راه‌اندازی Provider شکست خورد |
| `ProviderStarting` | `Cancelled` | لغو حین راه‌اندازی |
| `ProviderStarting` | `TimedOut` | Deadline حین راه‌اندازی گذشت |
| `Running` | `AwaitingApproval` | نیاز به تأیید میانی برای اثر حساس تازه |
| `Running` | `AwaitingElicitation` | Provider ورودی بیشتری از کاربر می‌خواهد (Elicitation، نه Approval) |
| `AwaitingApproval` (میانی) | `Running` | تأیید کاربر؛ ادامه همان اجرا |
| `AwaitingApproval` (میانی) | `Denied` | رد کاربر؛ اثرهای قبلی طبق قواعد Compensation گزارش یا جبران می‌شوند |
| `AwaitingElicitation` | `Running` | پاسخ کاربر رسید |
| `AwaitingElicitation` | `Failed` | کاربر رد کرد یا پاسخ نامعتبر بود |
| `AwaitingElicitation` | `Cancelled` | لغو توسط صدا زننده |
| `AwaitingElicitation` | `TimedOut` | Deadline گذشت |
| `Running` | `Succeeded` | نتیجه موفق و Output Schema معتبر |
| `Running` | `Failed` | خطای نرمال‌شده، از جمله `output_schema_invalid` |
| `Running` | `Cancelled` | لغو منتشر و توقف تأیید شد یا مهلت Kill گذشت |
| `Running` | `TimedOut` | Deadline گذشت و لغو منتشر شد |
| `Running` | `Unknown` | Crash یا قطع IPC پس از ثبت Intent برای اجرای غیر Idempotent؛ Outcome معلوم نیست |

- حالت‌های پایانی: `Succeeded`، `Failed`، `Denied`، `Cancelled`، `TimedOut`،
  `Expired`، `Unknown`؛ حالت پایانی هرگز دوباره باز نمی‌شود؛
- تلاش دوباره اجرای تازه‌ای با `execution_id` تازه، همان `correlation_id`،
  شماره تلاش بعدی و برای اجرای Keyed همان Idempotency Key است؛
- لغو در `Running` به Provider منتشر می‌شود و تا تأیید توقف یا مهلت Kill ادامه
  دارد؛ لغو یک اجرا Process مشترک Long-Lived و اجراهای دیگر را نمی‌کشد.

## ۷. Agent: ثبت، تعیین Agent اصلی و چرخه Run

سه ماشین جدا از هم‌اند و قاطی‌کردنشان ممنوع است: Lifecycle نمونه Provider
Agent (بخش‌های ۲ و ۳، چون Agent Provider قابلیت `agent.run` است و Process
خارجی آن مثل Tool در Sandbox می‌رود)، تعیین Agent اصلی (یک Slot تک‌مقداری
`main_agent_id`) و چرخه هر Run. Agent می‌تواند هم‌زمان تعیین‌شده به‌عنوان اصلی
و در Lifecycle در حالت `Stopped` یا `Failed` باشد: تعیین‌شدن یعنی مقصد پیش‌فرض
درخواست‌های کاربر، نه در دسترس بودن.

### ۷.۱ تعیین Agent اصلی و اتمیک‌بودن تغییر آن

حالت Slot یا `Empty` است (هیچ Agent اصلی نیست و Runtime قطعی کامل کار می‌کند)
یا `Designated(agent_id)`. Slot اختیاری Fallback هم همین قواعد را دارد و
Agent آن باید با Agent اصلی فرق داشته باشد.

| از | به | ماشه |
|---|---|---|
| `Empty` | `Designated(agent_id)` | فقط کاربر از کانال تعاملی با احراز هویت دوباره سیستم‌عامل (OS Re-Auth)؛ Agent مقصد ثبت‌شده و فعال است |
| `Designated(a)` | `Designated(b)` | فقط کاربر با OS Re-Auth؛ جایگزینی در هر زمان مجاز است |
| `Designated(a)` | `Empty` | فقط کاربر با OS Re-Auth؛ ورود به حالت بدون Agent اصلی |
| هر حالت | همان حالت | تلاش Agent برای تعیین خودش یا دیگری، یا درخواست بدون OS Re-Auth: `policy_denied`، بدون تغییر حالت و با Audit |

- تغییر تعیین یک تراکنش SQLite واحد است: بررسی Principal کاربر و OS Re-Auth،
  نوشتن مقدار تازه و رکورد Audit در همان تراکنش Commit می‌شوند؛ خواننده یا
  مقدار قبلی را می‌بیند یا مقدار تازه را، هرگز هر دو یا هیچ‌کدامِ میانی را
  نمی‌بیند و شکست تراکنش تعیین قبلی را دست‌نخورده نگه می‌دارد؛
- تغییر تعیین Runهای در جریان را نمی‌کشد: آن‌ها با زنجیره Principal و Budget
  ثبت‌شده خودشان تمام می‌شوند و درخواست تازه کاربر به Agent اصلی تازه می‌رود؛
- درخواست کاربر وقتی Agent اصلی پایین است در `received` صف می‌شود تا مهلت صف
  یا با `agent_unavailable` شکست می‌خورد؛ اگر Fallback تعیین شده باشد Run
  تازه زیر Fallback ساخته و در ژورنال مشخص می‌شود. Schedule و Workflow قطعی
  در هر دو حالت بی‌اثر می‌مانند؛
- بدون Agent اصلی هیچ Runای برای اجرای قطعی ساخته نمی‌شود و درخواست صریح به
  Agent اصلی با `main_agent_not_designated` رد می‌شود، نه با ساختن Agent پیش‌فرض.

### ۷.۲ چرخه یک Run

| حالت | معنا |
|---|---|
| `received` | درخواست پذیرفته و زنجیره Principal و Snapshot سقف Budget ثبت شده است؛ هنوز گامی برداشته نشده است |
| `planning` | Agent در حال تصمیم‌گیری است: پاسخ مستقیم، فراخوانی مدل یا Tool، یا Delegation |
| `delegating` | دست‌کم یک Sub-Run فعال است و والد منتظر نتیجه آن‌هاست |
| `executing` | فراخوانی `llm.*` یا Tool خود Agent در جریان است (چرخه اجرای بخش ۶) |
| `waiting_approval` | اقدام حساس منتظر تأیید کاربر است؛ تأییدکننده همیشه کاربر است، هرگز Agent والد یا خود Agent |
| `done` | پایانی؛ نتیجه و Artifactها برگشته‌اند |
| `stopped` | پایانی؛ توقف عمدی با دلیل ثبت‌شده: لغو کاربر یا `budget_exceeded`؛ نتیجه جزئی حفظ می‌شود |
| `failed` | پایانی؛ خطای نرمال‌شده کاتالوگ خطا با `cause_code` ثبت‌شده |

| از | به | ماشه |
|---|---|---|
| (ساخته‌شدن) | `received` | درخواست پذیرفته شد؛ زنجیره Principal، `correlation_id` و Snapshot Budget در ژورنال ثبت شد |
| `received` | `planning` | حلقه Agent شروع شد و بررسی Policy و Budget پیش از شروع گذشت |
| `received` | `failed` | `agent_unavailable` پس از مهلت صف، `main_agent_not_designated`، `policy_denied` یا `budget_exceeded` پیش از شروع |
| `received` | `stopped` | لغو کاربر پیش از شروع |
| `planning` | `executing` | فراخوانی `llm.*` یا Tool ارسال شد |
| `planning` | `delegating` | Sub-Run ساخته شد (بررسی‌های بخش ۷.۳ گذشتند) |
| `planning` | `waiting_approval` | اقدام حساس برنامه‌ریزی‌شده نیازمند تأیید کاربر است |
| `planning` | `done` | پاسخ نهایی بدون فراخوانی دیگر |
| `planning` | `failed` | خطای بازیابی‌ناپذیر حلقه Agent یا مدل، از جمله `model_unavailable` بدون مسیر جایگزین |
| `planning` | `stopped` | لغو کاربر یا رسیدن به سقف Budget بین گام‌ها (`budget_exceeded`) |
| `executing` | `planning` | نتیجه Tool یا مدل برگشت و گام بعدی تصمیم‌گیری است؛ خطای قابل بازیابی هم به‌صورت داده به همین حالت برمی‌گردد |
| `executing` | `waiting_approval` | اثر حساس تازه حین اجرا نیازمند تأیید میانی است |
| `executing` | `done` | نتیجه فراخوانی پاسخ نهایی است |
| `executing` | `failed` | خطای بازیابی‌ناپذیر، از جمله `outcome_unknown` اجرای غیر Idempotent که نیازمند Reconcile دستی است |
| `executing` | `stopped` | لغو منتشر و توقف تأیید شد، یا سقف Budget بین گام‌ها رسید؛ فراخوانی غیر Idempotent در جریان کورکورانه کشته نمی‌شود و طبق بخش ۶ بسته می‌شود |
| `delegating` | `delegating` | Sub-Run تازه‌ای در سقف Delegation موازی ساخته شد یا یکی از چند Sub-Run تمام شد و بقیه فعال‌اند |
| `delegating` | `planning` | همه Sub-Runها پایانی شدند و نتیجه‌ها جمع شدند |
| `delegating` | `executing` | والد هم‌زمان با Sub-Runهای فعال Tool خودش را اجرا می‌کند؛ Sub-Runها جدا ردیابی می‌شوند |
| `delegating` | `waiting_approval` | Sub-Run نیازمند تأیید کاربر است و درخواست به کاربر بالا می‌آید؛ ارجاع Sub-Run ثبت می‌شود |
| `delegating` | `done` | نتیجه Delegation همان پاسخ نهایی است و والد مستقیم برمی‌گرداند |
| `delegating` | `failed` | Sub-Run شکست خورد و سیاست Delegation برابر Fail-Fast است، یا همه Sub-Runها شکست خوردند |
| `delegating` | `stopped` | لغو یا سقف Budget والد؛ لغو به‌صورت بازگشتی به Sub-Runها منتشر می‌شود |
| `waiting_approval` | `planning` / `executing` / `delegating` | تأیید کاربر؛ بازگشت به حالت ثبت‌شده پیش از انتظار (`resume_state`) |
| `waiting_approval` | `planning` | رد کاربر یا `approval_timeout`؛ رد به‌صورت داده به Agent برمی‌گردد و همان Hash درخواست در همین Run دوباره پرسیده نمی‌شود |
| `waiting_approval` | `stopped` | لغو کاربر در انتظار تأیید |

- `done` و `stopped` و `failed` پایانی‌اند و انتقال خروجی ندارند؛ تلاش دوباره
  Run تازه‌ای با همان `correlation_id` است؛
- انتظار `waiting_approval` در سقف زمان Budget و Deadline فراخوانی شمرده
  نمی‌شود (هم‌قاعده بخش ۶)؛
- هر انتقال با زنجیره Principal، مصرف Budget تا آن لحظه و دلیل در ژورنال ثبت
  می‌شود تا Run از روی ژورنال بازسازی شود.

### ۷.۳ Sub-Run و Delegation

Sub-Run همان چرخه بخش ۷.۲ را دارد و علاوه بر آن `parent_run_id`، عمق
(`depth` برابر عمق والد به‌علاوه یک، سقف ۳)، Sub-Budget بریده‌شده از Budget
والد (Token، هزینه، گام، زمان) و Policy اشتراکی دارد: مجموعه Capability و
Grantهای Sub-Agent اشتراک والد و Manifest خودش است و هرگز از والد شل‌تر
نمی‌شود. زنجیره Principal در ژورنال کامل ثبت می‌شود:
`user -> main -> sub -> tool` با `correlation_id` مشترک.

پیش از ساخته‌شدن Sub-Run و به‌صورت اتمیک بررسی می‌شود: Agent مقصد در زنجیره
Principal نباشد (وگرنه `delegation_cycle`)، عمق از ۳ نگذرد (وگرنه
`delegation_depth_exceeded`)، حق Delegation در Manifest والد باشد، Sub-Budget
در Budget باقی‌مانده والد بگنجد و سقف Delegation موازی پر نباشد (وگرنه
`budget_exceeded` با `budget_kind` برابر `parallel_delegations` یا صف طبق
Manifest). رد هر بررسی یعنی Sub-Run ساخته نمی‌شود، رویداد رد روی Run والد ثبت
می‌شود و والد در `planning` می‌ماند.

- پایان Sub-Run نتیجه و Artifact را به والد می‌دهد؛ مصرف واقعی از Budget
  زنجیره کم و بخش مصرف‌نشده Sub-Budget به والد برمی‌گردد و حساب هزینه و Token
  به ازای هر زنجیره Principal ثبت می‌شود؛
- `stopped` یا `failed` شدن یک Sub-Run به‌خودی‌خود والد را نمی‌بندد، مگر
  سیاست Fail-Fast همان Delegation؛ لغو والد همیشه به Sub-Runها منتشر می‌شود؛
- Sub-Agent نمی‌تواند Agent اصلی تعیین کند، Policy را عوض کند، Workflow ثبت
  کند (فقط پیش‌نویس پیشنهاد می‌دهد که کاربر تأیید می‌کند) یا اقدام خودش را
  تأیید کند؛ تلاشش `policy_denied` با Audit است.

### ۷.۴ مسیریابی مدل و شکست آن

مسیریابی مدل حالت Run نیست؛ درون `executing` و به ازای هر فراخوانی `llm.*`
رخ می‌دهد. Router از روی Traitهای اعلام‌شده (Context، Modality، هزینه،
تأخیر، Locality/Privacy Class) به‌صورت قطعی Provider را انتخاب می‌کند و
Provider و مدل و Traitها و هزینه در ژورنال ثبت می‌شوند تا انتخاب بازسازی شود.
اتصال مدل Agent (Model Binding) یا Pin است (بدون مسیر جایگزین بیرون از همان
اتصال) یا ترجیح (مسیریابی دوباره در همان Traitها مجاز است) و این در Manifest
مشخص است.

| وضعیت | رفتار |
|---|---|
| Provider منتخب پیش از Dispatch در دسترس نیست | مسیر به Provider سازگار بعدی با همان Traitها؛ انتخاب تازه و دلیل ثبت می‌شود؛ Pin محلی (`local-only`) هرگز به Cloud نمی‌رود و کلید API از Keychain می‌آید و وارد Context نمی‌شود |
| هیچ Provider سازگاری نیست | فراخوانی با `model_unavailable` و `phase` برابر `before_dispatch` شکست می‌خورد؛ Run از `executing` به `planning` می‌رود اگر حلقه Agent مسیر جایگزین اعلام کرده باشد، وگرنه `failed` |
| Provider حین فراخوانی از دسترس خارج شد | `model_unavailable` با `phase` برابر `in_flight`؛ تلاش دوباره فقط برای فراخوانی Idempotent یا Keyed است تا هزینه دوبار شمرده نشود و هزینه نامعلوم صریح در حساب زنجیره ثبت می‌شود |
| کلید API مدل نیست | `secret_unavailable`؛ مسیریابی به Provider ناقض Locality یا Privacy Class برای دورزدن آن ممنوع است |
| سقف هزینه یا Token حین فراخوانی رسید | فراخوانی در جریان طبق قواعد لغو بخش ۶ بسته می‌شود و Run به `stopped` با دلیل `budget_exceeded` می‌رود؛ فراخوانی تازه‌ای شروع نمی‌شود |

## ۸. اجرای Workflow

| از | به | ماشه |
|---|---|---|
| `Pending` | `Running` | نسخه Graph قفل و گام اول آماده شد |
| `Pending` | `Cancelled` | لغو پیش از شروع |
| `Pending` | `Failed` | اعتبارسنجی تعریف یا ورودی شکست خورد |
| `Running` | `WaitingEvent` | گام منتظر Event است؛ ثبت علاقه پیش از بررسی وضعیت انجام شده است |
| `Running` | `WaitingTimer` | گام منتظر Timer دیواری یا یکنواخت است |
| `Running` | `AwaitingApproval` | گام حساس خارج از دامنه تأیید ثبت Workflow است |
| `Running` | `Compensating` | گام شکست خورد یا لغو شد و گام موفقِ قابل جبران وجود دارد |
| `Running` | `Succeeded` | همه گام‌ها موفق تمام شدند |
| `Running` | `Failed` | شکست گام بدون Compensation تعریف‌شده |
| `Running` | `Cancelled` | لغو توسط کاربر یا Policy بدون گام قابل جبران |
| `WaitingEvent` | `Running` | Event رسید و `event_ack` پس از Commit بادوام ارسال شد |
| `WaitingEvent` | `Failed` | Timeout انتظار یا `offset_expired` |
| `WaitingTimer` | `Running` | Timer رسید |
| `WaitingEvent`/`WaitingTimer` | `Cancelled` | لغو در انتظار |
| `AwaitingApproval` | `Running` | تأیید کاربر |
| `AwaitingApproval` | `Compensating` | رد کاربر و وجود گام قابل جبران |
| `AwaitingApproval` | `Cancelled` | رد یا لغو بدون گام قابل جبران |
| `Compensating` | `Failed` | جبران تمام شد و علت ورود شکست بود |
| `Compensating` | `Cancelled` | جبران تمام شد و علت ورود لغو یا رد Approval بود |

- حالت‌های پایانی: `Succeeded`، `Failed`، `Cancelled`؛ نسخه Graph برای کل
  اجرا قفل است (رویداد `workflow_version_pinned`، نه خطا)؛
- خروجی هر گام در ژورنال Workflow ذخیره می‌شود تا Resume پس از Crash ممکن باشد؛
- هر گام Idempotency Key خودش را دارد، Join با `all`/`any`/`quorum` کامل
  می‌شود و Compensation فقط برای گام موفق با پیش‌شرط وضعیت قبلی است.

## ۹. اشتراک Event و تحویل Event

`DeadLettered` حالت تحویل یک رویداد است، نه حالت Subscriber؛ Subscriber همچنان `Active` می‌ماند و رویدادهای بعدی را می‌گیرد.

انتقال‌های Subscriber: 
| از | به | ماشه |
|---|---|---|
| `Active` | `Lagging` | عمق صف Durable از ۸۰٪ سقف گذشت |
| `Lagging` | `Active` | عمق صف زیر ۵۰٪ سقف آمد (Hysteresis) |
| `Active`/`Lagging` | `Paused` | توقف توسط کاربر یا Policy |
| `Paused` | `Active` | ادامه و صف زیر ۵۰٪ سقف است |
| `Paused` | `Lagging` | ادامه و صف هنوز بالای ۸۰٪ سقف است |
| هر حالت | `Closed` | لغو اشتراک یا حذف Subscriber؛ پایانی |

انتقال‌های تحویل هر رویداد به Subscriber بادوام: 
| از | به | ماشه |
|---|---|---|
| `Queued` | `Delivered` | ارسال به Subscriber و انتظار `event_ack` |
| `Delivered` | `Acked` | `event_ack` پس از Commit بادوام Subscriber رسید؛ پایانی |
| `Delivered` | `RetryScheduled` | Timeout Ack یا قطع اتصال؛ تلاش بعدی با Backoff |
| `RetryScheduled` | `Delivered` | تلاش دوباره تحویل |
| `RetryScheduled` | `DeadLettered` | سقف تلاش (۵ بار) گذشت؛ پایانی برای این رویداد |
| `Queued` | `Expired` | Offset از افق نگهداری گذشت؛ `offset_expired` و Gap صریح؛ پایانی |

- Subscriber بادوام Offset را به ازای هر (Subscriber، Topic، Publisher) در
  SQLite نگه می‌دارد و بعد از Restart بازپخش می‌کند؛ تحویل حداقل یک‌بار است؛
- Subscriber گذرا صف محدود دارد، حداکثر یک‌بار می‌گیرد و در سرریز Gap صریح
  می‌گیرد، نه حذف خاموش؛ ترتیب FIFO فقط به ازای هر Publisher است؛
- مصرف‌کننده کند به Publisher فشار برنمی‌گرداند؛ صف Durable روی دیسک است.

## ۱۰. قواعد مشترک

1. هر انتقال زمان، ماشه و عامل را در ژورنال ثبت می‌کند؛
2. انتقال نامعتبر خطای `internal_error` است و هرگز بی‌صدا نادیده گرفته نمی‌شود؛
3. خواننده‌ها Snapshot نسخه‌دار می‌بینند و حالت میانی انتقال را نمی‌بینند؛
4. تست Unit همه انتقال‌های مجاز و همه انتقال‌های ممنوع هر جدول را پوشش می‌دهد
   (ماتریس کامل از کد Generate می‌شود، نه نمونه‌برداری دستی).

## اسناد مرتبط

- [کاتالوگ خطا](error-catalog.md) · [چک‌لیست پذیرش](acceptance-checklist.md) ·
  [مشاهده‌پذیری و عملکرد](../08-engineering/observability-and-performance.md)
- [ADR 0004: معناشناسی تحویل Event](../09-adr/0004-event-delivery-semantics.md) ·
  [ADR 0009: معناشناسی زمانی Scheduler](../09-adr/0009-scheduler-time-semantics.md) ·
  [ADR 0011: Agent اصلی تعیین‌شده توسط کاربر و مدل‌ها به‌عنوان قابلیت](../09-adr/0011-main-agent-and-model-capabilities.md)
