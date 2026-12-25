# چرخه عمر و سلامت Provider، Agent و مدل

**هدف این سند:** تعریف ماشین وضعیت کامل Instanceهای Provider، وضعیت چرخه عمر و سلامت Agentها و Providerهای مدل (`llm.*`)، سیگنال‌های سلامت، سیاست Restart و Circuit Breaker، و رفتار Shutdown.
**وضعیت:** Baseline v3.2 — 2026-12-25

## ۱. اصل مالکیت

وضعیت هر Instance فقط یک مالک دارد: Provider Manager با الگوی Actor.
بقیه اجزا با پیام درخواست تغییر می‌دهند و وضعیت را از Snapshot نسخه‌دار می‌خوانند.
هیچ جزئی وضعیت Instance را مستقیم نمی‌نویسد؛ این قاعده جلوی Split-Brain را می‌گیرد.

چرخه عمر از Invocation جداست: آماده بودن یک Provider یک چیز است و صدا زدن Capability آن چیز دیگر.
Tool نوع Long-Lived یک‌بار شروع می‌شود و برای صدها صدا زدن آماده می‌ماند.

از Baseline v3.2 Agent و مدل هم موجودیت چرخه عمر دارند، ولی هیچ‌کدام جزء Core نیستند: Agent ثبت‌شده Provider ‏`agent.run` است و مدل Provider ‏`llm.*`. سه لایه وضعیت از هم جدا می‌مانند و قاطی نمی‌شوند: وضعیت Instance ‏(Process یا حلقه اجرایی)، وضعیت Agent ‏(بخش ۱۱) و وضعیت هر اجرای Agent ‏(Agent Run). سلامت مدل هم سلامت Provider آن است و ماشین وضعیت جدا ندارد.

## ۲. وضعیت‌ها

| وضعیت | معنا | قابل انتخاب توسط Resolver |
|---|---|---|
| `Created` | Instance ساخته شده، هنوز شروع نشده | خیر |
| `Starting` | Process در حال بالا آمدن | خیر |
| `Handshaking` | مذاکره نسخه Protocol و اعلام Capabilityها | خیر |
| `Ready` | سالم و آماده اجرا | بله |
| `Draining` | کار جدید نمی‌گیرد، کار جاری را تمام می‌کند | خیر |
| `Stopping` | در حال توقف کنترل‌شده | خیر |
| `Stopped` | متوقف و آزادشده | خیر |
| `Failed` | شکست خورده، منتظر Restart یا تصمیم | خیر |
| `Quarantined` | به دلیل شکست تکراری کنار گذاشته شده | خیر |

## ۳. جدول انتقال‌ها

| از | رویداد | به | توضیح |
|---|---|---|---|
| `Created` | درخواست شروع | `Starting` | تخصیص منابع و ساخت Process |
| `Starting` | Process بالا آمد | `Handshaking` | شروع مذاکره Protocol |
| `Starting` | خطای اجرا یا Timeout شروع (۱۰ ثانیه) | `Failed` | ثبت دلیل در ژورنال |
| `Handshaking` | نسخه Protocol سازگار و Capabilityها تأیید شد | `Ready` | ورود به انتخاب Resolver |
| `Handshaking` | نسخه ناسازگار یا Manifest ناسازگار | `Failed` | خطای `unavailable` برای صدا زننده |
| `Ready` | سلامت بحرانی شد یا Heartbeat قطع شد | `Failed` | طبق بخش ۴؛ سلامت ضعیف فقط Health را `degraded` می‌کند و Lifecycle در `Ready` می‌ماند |
| `Ready` | درخواست توقف یا غیرفعال شدن Tool | `Draining` | سقف Drain برابر ۱۵ ثانیه |
| `Starting` / `Handshaking` | درخواست توقف | `Stopping` | لغو راه‌اندازی؛ Process کشته می‌شود |
| `Stopped` | درخواست شروع دوباره | `Created` | شمارنده‌ها حفظ، Instance تازه ساخته می‌شود |
| `Failed` | غیرفعال‌سازی توسط کاربر | `Stopped` | بدون Restart خودکار |
| `Quarantined` | غیرفعال‌سازی توسط کاربر | `Stopped` | خروج قطعی از قرنطینه |
| `Quarantined` | پایان قرنطینه و تلاش آزمایشی Half-Open | `Starting` | فقط یک تلاش؛ شکست یعنی قرنطینه دوباره |
| `Draining` | Crash Process | `Failed` | کار جاری با `unavailable` تمام می‌شود |
| `Draining` | کار جاری تمام شد یا سقف Drain گذشت | `Stopping` | کار باقی‌مانده لغو می‌شود |
| `Stopping` | Process با کد صفر تمام شد | `Stopped` | توقف تمیز |
| `Stopping` | Timeout توقف (۵ ثانیه) | `Stopped` | کشتن درخت Process اجباری |
| `Failed` | زمان Backoff رسید و Circuit بسته است | `Starting` | Restart خودکار |
| `Failed` | شکست‌های پیاپی به سقف رسید | `Quarantined` | طبق بخش ۵ |
| `Quarantined` | کاربر دستی آزاد کرد یا Tool به‌روز شد | `Created` | شمارنده شکست صفر می‌شود |
| `Starting`، `Handshaking`، `Ready`، `Draining` | Crash Process | `Failed` | کد خروج و آخرین خطای استاندارد ثبت می‌شود |

انتقالی که در این جدول نیست ممنوع است و در کد با Enum و تطبیق جامع (Exhaustive Match) enforce می‌شود.

## ۴. سیگنال‌های سلامت

| سیگنال | دوره | آستانه |
|---|---|---|
| Heartbeat پروتکل بومی | هر ۵ ثانیه | ۲ بار پیاپی از دست رفتن: Health ‏`degraded`؛ ۳ بار پیاپی: `Failed` |
| نرخ خطای منتسب به Provider | پنجره ۵ دقیقه | بالای ۲۰٪ با دست‌کم ۱۰ صدا زدن: Health ‏`degraded`؛ خطای `invalid_input` و `policy_denied` شمرده نمی‌شود |
| تأخیر پاسخ | پنجره ۵ دقیقه | p95 بالای `latency_budget_ms` اعلامی در Manifest (پیش‌فرض ۵۰٪ ‏`timeout_ms`): Health ‏`degraded` |
| مصرف حافظه | پیوسته | بالای ۹۰٪ سقف Manifest: Health ‏`degraded`؛ رسیدن به سقف: کشتن و `Failed` |
| مصرف CPU | پنجره ۱ دقیقه | بالای سقف Manifest به‌صورت پایدار: Health ‏`degraded` |

- Health سه مقدار دارد: `healthy`، `degraded`، `unhealthy` و از Lifecycle جداست. برگشت از `degraded` به `healthy` نیازمند دو بررسی سالم پیاپی است تا وضعیت نوسان نکند. Resolver فقط Instance در `Ready` را انتخاب می‌کند و Health در امتیاز اثر می‌گذارد.
- برای MCP Provider، Heartbeat با Ping پروتکل MCP یا صدا زدن سبک جایگزین می‌شود؛
  اگر Server هیچ‌کدام را پشتیبانی نکند، سلامت فقط از نرخ خطا و تأخیر سنجیده می‌شود.
- سلامت ورودی امتیازدهی Resolver است و مقدارش هنگام انتخاب در ژورنال اجرا ثبت می‌شود.
- برای Provider مدل (`llm.*`)، Heartbeat معنا ندارد: سلامت از نرخ خطا، تأخیر، `rate_limited` و در دسترس بودن Endpoint سنجیده می‌شود. Provider ابریِ از دسترس خارج، Health ‏`unhealthy` می‌گیرد و Resolver آن را کنار می‌گذارد؛ اگر هیچ Provider سازگار با قیدها (به‌ویژه `local_only`) نماند، خطا `model_unavailable` است و قید locality برای جبران شل نمی‌شود.
- نرخ خطای Agent از اجراهای ناموفق منتسب به خود Agent سنجیده می‌شود، نه از `policy_denied`، `budget_exceeded` یا خطای Toolهای زیرمجموعه‌اش؛ وگرنه Agent سالم به خاطر رد شدن Policy قرنطینه می‌شود.

## ۵. Restart و Circuit Breaker

- Backoff نمایی: ۱، ۲، ۴، ۸، ۱۶، ۳۲ و سقف ۶۰ ثانیه؛ با Jitter تصادفی تا ۲۰٪.
- ۵ شکست در ۵ دقیقه یعنی Circuit باز می‌شود و Instance به `Quarantined` می‌رود.
- Circuit پس از ۵ دقیقه یک تلاش آزمایشی (Half-Open) اجازه می‌دهد؛ موفقیت یعنی بسته شدن،
  شکست یعنی ۵ دقیقه دیگر قرنطینه.
- Restart Storm با سقف هم‌زمان مهار می‌شود: حداکثر ۳ Restart هم‌زمان در کل Runtime.
- Tool نوع `invocation` Restart خودکار ندارد؛ صدا زدن بعدی Instance تازه می‌سازد.
- کاربر همیشه می‌تواند از CLI وضعیت را ببیند و قرنطینه را دستی آزاد کند.

## ۶. شروع، توقف و Shutdown Runtime

ترتیب شروع Runtime:

1. باز کردن SQLite و اجرای Migrationهای معوق.
2. خواندن Registry و ساخت Snapshot.
3. شروع Providerهای Long-Lived فعال به ترتیب وابستگی اعلام‌شده در فیلد `depends_on` Manifest؛ چرخه وابستگی هنگام ثبت رد می‌شود. شروع تنبلانه پیش‌فرض است: Provider سرد هنگام اولین صدا زدن بالا می‌آید و زمان شروع داخل Deadline اجرا حساب می‌شود. Agentها و مدل‌ها برای شروع Runtime لازم نیستند: Registry Agentها و `main_agent_id` خوانده می‌شود، ولی هیچ Agent یا مدلی هنگام بوت صدا زده نمی‌شود و نبود Agent اصلی یا مدل، شروع قطعی Runtime و Scheduler و Workflowها را متوقف نمی‌کند.
4. شروع Scheduler و بازیابی Offset مشترک‌های پایدار Event.
5. پذیرش درخواست از CLI و Clientها.

ترتیب Shutdown برعکس است: توقف پذیرش کار جدید، Drain اجراهای جاری با سقف ۱۵ ثانیه،
توقف Providerها، ثبت Offsetها و بستن SQLite. Drain شامل اجراهای Agent جاری و درخت واگذاری آن‌هاست: واگذاری تازه در Shutdown پذیرفته نمی‌شود، اجرای Agent که در سقف Drain تمام نشود با `cancelled` بسته می‌شود و نتیجه جزئی و `usage` تا آن لحظه در ژورنال می‌ماند تا هزینه گم نشود. Shutdown باید Idempotent باشد:
صدا زدن دوباره آن خطا نیست. لغو با `CancellationToken` منتشر می‌شود و هر عملیات طولانی
باید آن را واقعاً رعایت کند؛ هیچ Lockای در طول `await` نگه داشته نمی‌شود.

## ۷. رفتار هنگام Crash میانه اجرا

- صدا زدن جاری با خطای `unavailable` تمام می‌شود، مگر Capability نوع `keyed` باشد
  که Runtime پس از Restart با همان کلید Idempotency یک‌بار Retry می‌کند.
- Capability نوع `non_idempotent` هرگز خودکار Retry نمی‌شود؛ صدا زننده تصمیم می‌گیرد.
- Crash در ژورنال با کد خروج، مدت عمر Instance و آخرین خطای استاندارد بریده‌شده ثبت می‌شود.
- Secret و داده حساس کاربر در Log Crash نمی‌آید.

## ۸. بودجه‌های زمانی

| عملیات | سقف |
|---|---|
| شروع Process تا پایان Handshake | ۱۰ ثانیه |
| Drain هنگام توقف | ۱۵ ثانیه |
| توقف تمیز پس از Drain | ۵ ثانیه، سپس کشتن اجباری |
| سرد شروع کل Daemon تا پذیرش درخواست | ۳۰۰ میلی‌ثانیه، بدون احتساب Toolهای Long-Lived و Migration معوق؛ Migration جداگانه گزارش می‌شود |
| تشخیص Crash و علامت `Failed` | حداکثر ۱ ثانیه |

## ۹. معیار پذیرش

- [ ] هر انتقال خارج از جدول بخش ۳ در تست رد می‌شود.
- [ ] قطع سه Heartbeat پیاپی Instance را به `Failed` می‌برد و Resolver دیگر آن را انتخاب نمی‌کند (`lifecycle_heartbeat_failure`).
- [ ] پنج شکست در پنج دقیقه قرنطینه می‌سازد و Restart Storm رخ نمی‌دهد.
- [ ] Shutdown با اجرای جاری، کار را Drain یا با خطای روشن لغو می‌کند و Process یتیم نمی‌ماند.
- [ ] Crash میانه اجرای `keyed` با همان کلید Retry می‌شود و اثر دو برابر نمی‌شود.
- [ ] آزادسازی دستی قرنطینه از CLI کار می‌کند و در Audit ثبت می‌شود.
- [ ] Runtime بدون هیچ Agent اصلی و بدون هیچ مدل، کامل شروع می‌شود و Schedule و Workflow قطعی اجرا می‌شوند (`runtime_starts_without_agent`).
- [ ] از دسترس خارج شدن Agent اصلی، درخواست کاربر را طبق بخش ۱۱ صف یا با `agent_unavailable` تمام می‌کند و Schedule و Workflow جاری را مختل نمی‌کند (`main_agent_down_isolated`).
- [ ] شکست تکراری منتسب به Agent آن را قرنطینه می‌کند، ولی `policy_denied` و `budget_exceeded` در شمارنده شکست Agent حساب نمی‌شود (`agent_quarantine_attribution`).

## ۱۰. لغو و Instance مشترک

لغو یک اجرا هرگز Process مشترک Long-Lived را نمی‌کشد: فقط پیام لغو پروتکل برای همان
`execution_id` می‌رود و پاسخ دیررس دور ریخته می‌شود. کشتن درخت Process فقط برای Instance
اختصاصی Invocation یا هنگام توقف کنترل‌شده Instance مجاز است. سه لغو بی‌پاسخ پیاپی روی یک
Instance یعنی Restart کنترل‌شده با Drain اجراهای دیگر، نه کشتن ناگهانی.

## ۱۱. چرخه عمر و سلامت Agent

Agent موجودیت ثبت‌شده است، نه Process: وضعیت Agent از وضعیت Instance اجراکننده‌اش جداست. Agent با حلقه داخلی (Built-in Agent Loop) Process ندارد و وضعیت Instance برایش معنا ندارد؛ Agent بیرونی Process دارد و آن Process دقیقاً تابع ماشین وضعیت بخش ۲ و Sandbox Toolهاست.

| وضعیت Agent | معنا | قابل واگذاری (`agent.run`) |
|---|---|---|
| `Registered` | Manifest ثبت شده، Grant یا Binding مدل تأیید نشده | خیر |
| `Enabled` | فعال و آماده پذیرش واگذاری | بله، تابع Policy و بودجه |
| `Degraded` | فعال ولی سلامت ضعیف: نرخ شکست بالا، مدل Bindingشده ناسالم یا تأخیر زیاد | بله، با امتیاز کمتر در انتخاب و علامت در Catalog |
| `BudgetExhausted` | سقف بودجه دوره‌ای Manifest تمام شده | خیر تا بازنشانی دوره یا افزایش سقف توسط کاربر؛ خطا `budget_exceeded` |
| `Disabled` | کاربر غیرفعالش کرده | خیر؛ خطا `agent_unavailable` |
| `Quarantined` | شکست تکراری منتسب به خود Agent | خیر؛ خطا `agent_unavailable` |
| `Broken` | Manifest، System Prompt یا Binding مدل نامعتبر شده | خیر تا اصلاح و تأیید دوباره کاربر |

- انتقال‌ها: `Registered` با تأیید Grant و Binding توسط کاربر به `Enabled` می‌رود؛ `Enabled` با سلامت ضعیف `Degraded` و با دو بررسی سالم پیاپی دوباره `Enabled` می‌شود؛ تمام شدن سقف دوره‌ای `BudgetExhausted` می‌سازد و بازنشانی دوره یا تصمیم کاربر آن را به `Enabled` برمی‌گرداند؛ ۵ شکست منتسب به Agent در ۵ دقیقه یعنی `Quarantined` با همان Backoff و Half-Open بخش ۵؛ آزادسازی قرنطینه فقط دستی توسط کاربر یا با به‌روزرسانی Manifest و تأیید دوباره ممکن است و در Audit ثبت می‌شود.
- شکست یک اجرای Agent به‌تنهایی وضعیت Agent را عوض نمی‌کند؛ فقط در نرخ سلامت شمرده می‌شود. لغو اجرا، `policy_denied` و `budget_exceeded` شکست Agent نیستند.
- وضعیت هر اجرای Agent جداست: `Queued`، `Running`، `WaitingApproval`، `Succeeded`، `Failed`، `Cancelled`، `BudgetExceeded`. چند اجرای هم‌زمان یک Agent مجاز است تا سقف موازی Policy؛ هر اجرا بودجه و Correlation ID خودش را دارد و لغو اجرای والد، درخت واگذاری زیر آن را هم لغو می‌کند.
- سلامت Agent در Catalog و برای Agent اصلی دیده می‌شود (بخش Catalog سند Registry) تا واگذاری به Agent ناسالم آگاهانه باشد؛ ولی دیدن سلامت، اجازه واگذاری نمی‌سازد و Policy همچنان تصمیم‌گیر است.

### Agent اصلی و نبود یا خرابی آن

- حداکثر یک Agent اصلی وجود دارد (`main_agent_id`) و تعیین یا تعویض آن فقط کار کاربر از کانال تعاملی با احراز هویت دوباره سیستم‌عامل است؛ هیچ Agentای، از جمله خود Agent اصلی، نمی‌تواند آن را تعیین یا عوض کند. جزئیات ثبت در سند Registry، Catalog و Resolver است.
- صفر Agent اصلی وضعیت معتبر است: Runtime قطعی، Scheduler، Workflow و صدا زدن مستقیم Tool و `llm.*` توسط کاربر کامل کار می‌کنند؛ فقط مسیریابی پیش‌فرض درخواست‌های کاربر به Agent وجود ندارد.
- Agent اصلیِ `Disabled`، `Quarantined`، `Broken` یا `BudgetExhausted` یعنی درخواست کاربر یا در صف می‌ماند تا برگشت او (با سقف انتظار اعلام‌شده به کاربر) یا با خطای ساخت‌یافته `agent_unavailable` تمام می‌شود؛ انتخاب میان صف و خطا تنظیم کاربر است، نه حدس Runtime. Schedule و Workflow و Eventهای قطعی در هر دو حالت بی‌تأثیر ادامه می‌دهند.
- کاربر می‌تواند Agent جایگزین (Fallback) تعیین کند؛ جایگزینی فقط برای همان درخواست است، `main_agent_id` را عوض نمی‌کند، در ژورنال و Audit ثبت می‌شود و Agent جایگزین بودجه و Policy خودش را دارد، نه امتیاز Agent اصلی را.
- تعویض Agent اصلی در میانه اجرا، اجراهای جاری را قطع نمی‌کند؛ از درخواست بعدی اعمال می‌شود و زنجیره Principal اجراهای قبلی همان می‌ماند که ثبت شده است.

## اسناد مرتبط

- [قرارداد Capability](capability-contract.md)
- [Tool، Provider و Manifest](tool-provider-manifest.md)
- [Registry، Catalog و Resolver](registry-catalog-resolver.md)
- [موتور اجرا](../03-runtime/execution-engine.md)
- [رویدادها](../03-runtime/events.md)
