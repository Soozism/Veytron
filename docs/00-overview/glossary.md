# واژه‌نامه

**هدف این سند:** تعریف دقیق و یکدست واژه‌های دامنه؛ هر سند دیگری باید همین معنا را به کار ببرد.
**وضعیت:** Baseline v3.2 — 2026-12-25

## ۱. قاعده استفاده

- هر واژه این سند یک معنای فنی مشخص دارد؛ استفاده استعاری یا مترادف آزاد ممنوع است.
- واژه‌های انگلیسی با همان املای لاتین در متن فارسی می‌آیند تا با کد و Schema یکی باشند.
- واژه جدید اول اینجا تعریف می‌شود، بعد در سند یا کد استفاده می‌شود.

## ۲. مفاهیم اصلی

| واژه | تعریف دقیق |
|---|---|
| Capability | قرارداد عملکردی نسخه‌بندی‌شده: شناسه، Schema ورودی و خروجی، Side Effect، Idempotency و خطاهای ممکن |
| Tool | واحد قابل نصب و قابل کشف که یک یا چند Capability ارائه می‌دهد |
| Provider | پیاده‌سازی اجرایی یک Capability؛ برای Tool می‌تواند Built-in، Process مستقل یا MCP Server باشد، برای `agent.run` یک Agent ثبت‌شده و برای `llm.*` یک Provider مدل است |
| Instance | نمونه در حال اجرای یک Provider با Lifecycle و Health مشخص |
| Manifest | فایل توصیف Tool: شناسه، نسخه، Capabilityها، مجوزهای درخواستی و امضا |
| Registry | منبع حقیقت Metadataها؛ Descriptor نگه می‌دارد و چیزی اجرا نمی‌کند |
| Catalog | مدل خواندنی مشتق از Registry برای مصرف‌کننده‌ها؛ سازگاری نهایی دارد |
| Descriptor | رکورد Metadata یک Tool یا Capability در Registry |
| Resolver | انتخاب Provider مناسب برای یک Capability بر اساس قاعده قطعی و ثبت‌شده |
| Executor | مسیر یگانه اجرای Capability با Policy، Timeout، Cancellation و ژورنال |
| Host | محیط اجرای Provider: In-Process برای Built-in، Process Host، آداپتور MCP |
| Caller | صدا زننده در معنای عام؛ در تصمیم Policy همیشه Principal احرازشده منظور است |
| Principal | کنشگر احرازشده: User، Agent اصلی، Sub-agent، Workflow-run یا Tool؛ Policy روی او اعمال می‌شود |
| Agent | موجودیت ثبت‌شده با Manifest شامل شناسه، نام نمایشی، اتصال مدل، ارجاع System Prompt، مجموعه Capability مجاز، سقف بودجه و حق واگذاری؛ Provider Capability به نام `agent.run` است و Agent مرکزی داخلی وجود ندارد |
| Agent اصلی / Main Agent | تنها Agent ثبت‌شده‌ای که کاربر با `main_agent_id` برای دریافت پیش‌فرض درخواست‌ها و هماهنگی Agentها و مدل‌ها و Toolها تعیین کرده است؛ صفر یا یک مورد، تعیین فقط توسط کاربر از کانال تعاملی با احراز مجدد سیستم‌عامل و Audit؛ امتیازش Grant محدود است، نه دور زدن Policy |
| Sub-agent | Agent ثبت‌شده‌ای که در یک اجرا از Agent اصلی یا Agent دیگر واگذاری گرفته است؛ Policy آن اشتراک Policyهای زنجیره و هرگز شل‌تر نیست و عمق واگذاری حداکثر ۳ است |
| Fallback Agent | Agent ثبت‌شده‌ای که کاربر از پیش برای جایگزینی هنگام از دسترس خارج شدن Agent اصلی تعیین کرده است؛ بدون آن، درخواست کاربر صف یا خطای ساخت‌یافته می‌گیرد |
| Agent Registry | بخش Registry که Manifest و وضعیت Agentهای ثبت‌شده و `main_agent_id` را نگه می‌دارد؛ چیزی اجرا نمی‌کند |
| Agent Loop | میزبان داخلی اجرای Agent ثبت‌شده؛ خودش Agent و Principal و صاحب اختیار نیست و با Agent مرکزی داخلی یکی نیست |
| `agent.run` | Capability اجرای Agent ثبت‌شده؛ ورودی وظیفه و ارجاع Context، خروجی نتیجه و Artifact؛ با پروتکل بومی یا Agent Loop داخلی و فرایند Agent خارجی در Sandbox مثل Tool |
| Model Capability | Capability فضای نام `llm.*` مانند `llm.chat` و `llm.embed` و `llm.vision` و `llm.transcribe`؛ مدل Principal نیست و از مسیر Executor و Policy و ژورنال عبور می‌کند |
| Model Provider | Provider یک Model Capability، مانند API سازگار با OpenAI یا Ollama و مدل محلی؛ ویژگی اعلام‌شده‌اش Context و Modality و هزینه و تأخیر و رده حریم خصوصی و محلی بودن است |
| Model Binding | اتصال اعلام‌شده Agent به مدل یا قاعده انتخاب آن؛ Agent می‌تواند به‌جای آن مستقیم `llm.*` صدا بزند |
| Model Routing | انتخاب قطعی و ثبت‌شده Model Provider بر اساس ویژگی اعلام‌شده؛ Pin محلی یعنی انتخاب فقط از Providerهای محلی مجاز است |
| Delegation | واگذاری وظیفه از یک Agent به Agent دیگر از راه `agent.run`، با Sub-budget و تشخیص چرخه و سقف واگذاری موازی |
| Sub-budget | سقف توکن و هزینه و گام و زمان بریده‌شده از بودجه واگذارکننده برای یک Delegation؛ مجموع مصرف زنجیره از بودجه ریشه بیشتر نمی‌شود |
| Principal Chain | زنجیره احرازشده User ← Agent اصلی ← Sub-agent ← Tool با شناسه همبستگی در ژورنال؛ حساب توکن و هزینه به ازای همین زنجیره است |
| Trigger Source | منبع بیداری اجرا: Manual، Schedule یا Event؛ کنشگر نیست و هویت ندارد |
| Runtime API | قرارداد IPC محلی نسخه‌بندی‌شده بین CLI یا UI و Daemon، با توکن Session و بررسی PID همتا |
| Store | لایه پایداری SQLite و Blob؛ منطق دامنه ندارد |

## ۳. اجرا و هماهنگی

| واژه | تعریف دقیق |
|---|---|
| Invocation | یک بار صدا زدن Capability با ورودی مشخص و شناسه یکتا |
| Execution Journal | ژورنال Append-only با رکورد intent پیش از اجرا و outcome پس از آن؛ Payload پیش‌فرض Hash و Metadata است، نه متن کامل |
| Dead-Letter | مقصد Event پایداری که پس از سقف تلاش تحویل نشده؛ Offset آن جلو می‌رود و بازپخش دستی ممکن است |
| Workflow | ترکیب قطعی گام‌ها که هر گام یک Invocation است |
| Step | یک گام Workflow با Idempotency Key و وضعیت ثبت‌شده |
| Compensation | عمل جبرانی تعریف‌شده برای برگرداندن اثر یک گام انجام‌شده |
| Event | واقعیت رخ‌داده با شناسه، زمان، ناشر و Payload؛ دستور نیست |
| Subscription | اشتراک یک مصرف‌کننده در یک نوع Event با سیاست تحویل مشخص |
| Durable Subscriber | اشتراکی که Offset آن در SQLite ذخیره و پس از Restart ادامه می‌یابد |
| Ephemeral Subscriber | اشتراک موقت در حافظه؛ از دست رفتن Event برای آن مجاز است |
| Trigger | قاعده‌ای که Event یا زمان را به شروع Workflow یا Invocation وصل می‌کند |
| Schedule | تعریف اجرای زمانی با منطقه زمانی IANA و سیاست اجرای از دست‌رفته |

## ۴. امنیت و اعتماد

| واژه | تعریف دقیق |
|---|---|
| Policy | قاعده allow/ask/deny برای هر Capability به ازای هر Principal احرازشده و دامنه ورودی |
| Approval | تأیید صریح کاربر در کانال تعاملی برای اجرای مشخص، گره‌خورده به Hash Capability و Provider و ورودی و نسخه Grant و Policy |
| Side Effect | رده اثر Capability: none، read، write، external، destructive |
| Grant | مجوز مشخص مسیر فایل، شبکه یا دستگاه که به نسخه مشخص Tool و Hash بسته آن داده شده است |
| Trust Tier | سطح اعتماد Provider: built-in، signed با کلید پین‌شده سازنده یا پروژه، یا unsigned فقط در حالت توسعه محلی صریح |
| Audit | ثبت اجباری و Tamper-Evident تصمیم Policy و نتیجه اجرا با زنجیره Hash و Checkpoint امضاشده؛ روی دیسک محلی «غیرقابل ویرایش» ادعا نمی‌شود |
| Secret | داده محرمانه در Keychain سیستم‌عامل؛ هرگز در Manifest و Config و لاگ نیست |
| Prompt Injection | تلاش محتوای داده برای تبدیل شدن به دستور؛ در Veytron همیشه داده است |

## ۵. چرخه عمر و سلامت

| واژه | تعریف دقیق |
|---|---|
| Lifecycle | ماشین حالت Instance از کشف تا توقف نهایی |
| Health | وضعیت سلامت جاری Instance: healthy، degraded، unhealthy |
| Handshake | مذاکره نسخه پروتکل و Capabilityها در آغاز ارتباط Host و Provider |
| Circuit Breaker | توقف موقت Restart پس از شکست‌های پیاپی برای جلوگیری از Restart Storm |
| Backoff | افزایش تدریجی فاصله Restart تا سقف مشخص |
| Drain | توقف پذیرش کار جدید و تمام کردن کارهای در جریان قبل از Shutdown |

## ۶. داده و Fact

| واژه | تعریف دقیق |
|---|---|
| Fact | گزاره ذخیره‌شده با Provenance کامل: منبع، زمان، اطمینان و گوینده |
| Provenance | سابقه منشأ یک Fact؛ بدون آن Fact معتبر نیست |
| Quarantine | وضعیت Fact گفته مدل تا تأیید کاربر یا تأیید منبع دوم |
| Blob | داده باینری در فایل جدا با ارجاع هش محتوا، نه داخل پیام پروتکل |
| Snapshot | تصویر سازگار و نسخه‌دار از Registry برای خواننده‌ها |
| Owner | مالک رکورد دامنه؛ `owner_id` و `device_id` روی رکوردهای دامنه‌اند، نه جدول واسط و نه رکورد Audit که هویتش از زنجیره و Checkpoint می‌آید؛ در حالت تک‌کاربره مقدار ثابت محلی دارند و `device_id` هنگام نصب ساخته و با نصب دوباره چرخانده می‌شود |

## ۷. تمایزهای پرتکرار

| اشتباه رایج | تمایز درست |
|---|---|
| Tool همان Capability است | Tool واحد نصب است؛ Capability قرارداد عملکردی است |
| Registry اجرا می‌کند | Registry فقط Metadata دارد؛ Executor اجرا می‌کند |
| Catalog منبع حقیقت است | Registry منبع حقیقت است؛ Catalog مشتق و نسخه‌دار است |
| Event یک دستور است | Event واقعیت گذشته است؛ Trigger از آن دستور می‌سازد |
| Agent مرکز سیستم است | Agent موجودیت ثبت‌شده و Principal اختیاری است؛ Runtime بدون هیچ Agentای کامل کار می‌کند |
| Agent اصلی یعنی اختیار کامل | Agent اصلی Grant محدود دارد؛ Policy را تغییر نمی‌دهد، خودش را تعیین نمی‌کند، Workflow ثبت نمی‌کند و عمل خودش را تأیید نمی‌کند |
| Agent Loop همان Agent داخلی است | Agent Loop فقط میزبان اجراست؛ Agent مرکزی داخلی با شخصیت و اختیار خودش وجود ندارد |
| مدل همان Agent است | مدل Model Capability در فضای `llm.*` است؛ Agent موجودیت ثبت‌شده‌ای است که ممکن است مدل صدا بزند |
| Sub-agent Policy خودش را دارد | Policy Sub-agent اشتراک زنجیره است و هرگز از واگذارکننده شل‌تر نمی‌شود |
| Schedule یا Event صدا زننده است | آن‌ها Trigger Sourceاند؛ Principal اجرای زمان‌بندی‌شده Workflow-run است |
| Process Isolation یعنی امنیت | امنیت از Policy و Grant و Audit می‌آید، نه از جدا بودن Process |
| MCP رقیب Veytron است | MCP پروتکل صدا زدن است؛ Veytron لایه اجرا و زمان‌بندی است |

## ۸. شناسه‌ها و نسخه‌ها

- شناسه Capability به شکل `domain.action` است، مثل `activity.session.read` و `agent.run` و `llm.chat`؛ فضای نام `llm.*` فقط برای Model Capabilityهاست.
- `main_agent_id` یا تهی است (صفر Agent اصلی) یا شناسه دقیقاً یک Agent ثبت‌شده؛ مقدار دوم هم‌زمان وجود ندارد.
- نسخه Capability معنایی است؛ Major درخواستی را Caller یا تعریف Workflow اعلام می‌کند و Resolver بالاترین Minor و Patch سازگار را انتخاب می‌کند؛ بازه آزاد نسخه وجود ندارد و نبود Major درخواستی یعنی خطای صریح، نه ارتقای حدسی.
- سازگاری Minor یعنی فقط افزودن فیلد ورودی اختیاری با پیش‌فرض و فیلد خروجی تازه؛ تغییر معنا، Side Effect، Idempotency یا Streaming تغییر Major است. نسخه Capability از نسخه Tool و Provider جداست و هر سه در ژورنال ثبت می‌شوند.
- هر Invocation و Event و اجرای Workflow شناسه یکتای سراسری دارد و همین شناسه
  در ژورنال، لاگ و Trace برای همبستگی استفاده می‌شود.
- زمان‌ها در ذخیره‌سازی UTC و در نمایش با منطقه زمانی کاربرند؛ Schedule همیشه
  منطقه زمانی IANA خودش را صریح دارد.

## ۹. واژه‌های ممنوع یا مبهم

واژه‌های زیر در اسناد و کد استفاده نمی‌شوند، چون معنای دقیق ندارند:

| واژه مبهم | جایگزین دقیق |
|---|---|
| پلاگین | Tool با Host مشخص: Built-in، Process یا MCP |
| سرویس | Daemon، Provider یا سامانه شبکه‌ای، هر کدام که منظور است |
| پیام | درخواست Invocation، Event یا پاسخ؛ نوع آن صریح گفته می‌شود |
| حافظه | Fact با Provenance یا وضعیت Store |
| هوشمند | قابلیت مشخص مدل، با نام و مرز آن |

اگر واژه‌ای در بازبینی سند مبهم دیده شود، یا اینجا تعریف می‌شود یا حذف می‌گردد.

## ۱۰. معادل ثابت دوزبانه

| English | معادل ثابت فارسی |
|---|---|
| Caller | صدا زننده |
| Component | کامپوننت |
| Principal | کنشگر احرازشده |
| Trigger Source | منبع بیداری |
| Local-First / LLM-Optional | با همین املا و حروف بزرگ در همه اسناد |
| Main Agent | Agent اصلی |
| Model Capability | قابلیت مدل، با شناسه `llm.*` |

## اسناد مرتبط

- [چشم‌انداز](vision.md)
- [اصول و Invariantها](principles-and-invariants.md)
- [مدل کامپوننت‌ها](../01-architecture/component-model.md)
- [جریان داده](../01-architecture/data-flow.md)
