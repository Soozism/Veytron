# Registry، Catalog و Resolver

**هدف این سند:** تعریف منبع حقیقت Metadata شامل رجیستری Agentها و تعیین Agent اصلی، مدل خواندنی Catalog و الگوریتم قطعی انتخاب Provider از جمله مسیریابی `llm.*` و `agent.run`، همراه با مدل سازگاری هر سه.
**وضعیت:** Baseline v3.2 — 2026-12-25

## ۱. تفکیک سه نقش

| جزء | نقش | مالک داده |
|---|---|---|
| Registry | منبع حقیقت Tool، Provider، Capability، Agent و مدل ثبت‌شده و `main_agent_id` | SQLite و Snapshot حافظه |
| Catalog | مدل خواندنی مشتق‌شده برای جست‌وجو و نمایش و Agent | مشتق از Registry و سلامت |
| Resolver | انتخاب یک Provider برای یک درخواست مشخص | بدون وضعیت؛ تابع خالص روی Snapshot رجیستری و Snapshot سلامت نسخه‌دار |

Registry اجرا نمی‌کند، Catalog تصمیم نمی‌گیرد و Resolver وضعیت نگه نمی‌دارد.
این تفکیک جلوی God Object شدن Runtime را می‌گیرد.

از Baseline v3.2 هیچ Agent داخلیِ Core وجود ندارد: Agentها و مدل‌ها مثل Tool ثبت می‌شوند و در همان Registry می‌نشینند. Agent ثبت‌شده Provider ‏`agent.run` و مدل Provider ‏`llm.*` است، پس انتخاب آن‌ها هم کار Resolver است، نه مسیر جدا و پنهان.

## ۲. Registry: منبع حقیقت

- ذخیره‌سازی: SQLite با WAL؛ هر رکورد `owner_id` و `device_id` دارد، حتی در حالت تک‌کاربره.
- Snapshot حافظه پشت `RwLock` است و هر تغییر، `registry_version` را یک واحد بالا می‌برد.
- خواننده همیشه Snapshot کامل و نسخه‌دار می‌بیند؛ وضعیت نیمه‌کاره (Torn State) وجود ندارد.
- نوشتن فقط از مسیر نصب، حذف، فعال‌سازی و به‌روزرسانی Grant انجام می‌شود و در Audit ثبت می‌گردد. ترتیب نوشتن Write-Through است: اول SQLite با `synchronous = FULL`، بعد انتشار Snapshot حافظه با نسخه تازه؛ هنگام شروع، Snapshot فقط از SQLite بازسازی می‌شود.
- سلامت و وضعیت Instance در Registry نیست؛ مالک آن Provider Manager است.

رکوردهای اصلی:

| رکورد | کلید | محتوای کلیدی |
|---|---|---|
| `tool` | `tool_id + version` | Manifest، Hash بسته، سطح اعتماد، وضعیت نصب |
| `provider` | `provider_id` | Tool، نوع Host، حالت چرخه عمر، سقف منابع |
| `capability_offer` | `provider_id + capability_id + version` | قرارداد کامل Capability |
| `grant` | `tool_id + tool_version + package_hash + grant_kind + target` | مسیر، دامنه شبکه یا نام Secret تأییدشده؛ Update Grant را به ارث نمی‌برد |
| `policy_rule` | `capability_id + principal_class + trigger_source + resource_pattern?` | تصمیم `allow` یا `ask` یا `deny`؛ الگوی URI برای Resourceها |
| `agent` | `agent_id` | Manifest Agent: نام نمایشی، Binding مدل، ارجاع System Prompt و Hash آن، مجموعه Capability مجاز، سقف‌های بودجه، حقوق واگذاری، وضعیت چرخه عمر |
| `model_offer` | `provider_id + capability_id + version` | Offer ‏`llm.*` همراه Traitها: Context، modality، هزینه، کلاس تأخیر، locality و کلاس حریم خصوصی |
| `main_agent` | رکورد تک‌تایی (Singleton) | `main_agent_id` و `fallback_agent_id` اختیاری؛ هر دو nullable و فقط با اقدام کاربر نوشته می‌شوند |

وضعیت نصب Tool: `registered` (ثبت‌شده، Grant تأییدنشده)، `enabled`، `disabled`، `broken`
(Manifest یا Hash نامعتبر). فقط `enabled` وارد انتخاب Resolver می‌شود.

### رجیستری Agent و تعیین Agent اصلی

- Agent با Manifest خودش ثبت می‌شود (قالب در سند Tool، Provider و Manifest): `agent_id` یکتا، نام نمایشی، Binding مدل (Provider و مدل مشخص یا قیدهای `llm.*`)، ارجاع System Prompt با Hash پین‌شده، مجموعه Capability مجاز، سقف‌های بودجه (Token، هزینه، گام، زمان) و حقوق واگذاری (اجازه واگذاری، سقف عمق تا حداکثر ۳، Agentهای مقصد مجاز). ثبت Agent یعنی رکورد `agent` و یک `capability_offer` برای `agent.run@1`؛ Agent ثبت‌شده تا تأیید Grant و Binding توسط کاربر در وضعیت `Registered` می‌ماند و وارد انتخاب Resolver نمی‌شود.
- وضعیت چرخه عمر Agent ‏(`Registered`، `Enabled`، `Degraded`، `BudgetExhausted`، `Disabled`، `Quarantined`، `Broken`) در سند چرخه عمر و سلامت تعریف شده و مالک گذارهایش Provider Manager است؛ Registry فقط وضعیت ثبت و Manifest را نگه می‌دارد.
- `main_agent_id` حداکثر یک مقدار دارد و می‌تواند خالی باشد: صفر یا یک Agent اصلی. تعیین، تعویض و حذف آن فقط توسط کاربر از کانال تعاملی و با احراز هویت دوباره سیستم‌عامل انجام می‌شود و در Audit ثبت می‌گردد. هیچ Agentای، از جمله Agent اصلی فعلی، و هیچ Workflow یا Scheduleای حق نوشتن این رکورد را ندارد و فیلد متناظر در Manifest Agent رد می‌شود تا Agent خودش را Agent اصلی اعلام نکند.
- Agent اصلی باید در لحظه تعیین `Enabled` باشد؛ بعداً غیرفعال یا قرنطینه شدنش `main_agent_id` را خودکار پاک یا عوض نمی‌کند، فقط رفتار درخواست کاربر طبق سند چرخه عمر (صف یا `agent_unavailable`) اعمال می‌شود. `fallback_agent_id` اختیاری هم فقط با همان اقدام کاربر تعیین می‌شود.
- تعویض Agent اصلی از درخواست بعدی اعمال می‌شود و اجراهای جاری و زنجیره Principal ثبت‌شده آن‌ها دست نمی‌خورد. حذف Agentای که Agent اصلی یا جایگزین است، اول نیازمند حذف صریح همان تعیین توسط کاربر است؛ Registry ارجاع آویزان نگه نمی‌دارد.
- تغییر Manifest Agent (مدل، System Prompt، مجموعه مجاز، سقف بودجه، حقوق واگذاری) نسخه تازه می‌سازد و گسترش مجموعه مجاز یا سقف بودجه نیازمند تأیید دوباره کاربر است؛ تنگ‌تر کردن آن‌ها بی‌درنگ اعمال می‌شود. هیچ تغییری به اجراهای جاری سرایت نمی‌کند.

## ۳. Catalog: مدل خواندنی

- Catalog از Registry و وضعیت سلامت Provider Manager ساخته می‌شود و سازگاری آن Eventual است.
- هر پاسخ Catalog شامل `registry_version` و زمان ساخت است تا مصرف‌کننده بداند چقدر تازه است.
- Catalog برای UI، CLI و Agent است؛ Agent فقط Catalog را می‌بیند و به Registry دسترسی ندارد.
- جست‌وجو بر اساس شناسه، عنوان، توضیح و کلاس اثر جانبی انجام می‌شود.
- Capability غیرفعال یا Provider ناسالم در نمای Catalog کاربر با دلیل مشخص علامت می‌خورد، حذف نمی‌شود؛
  کاربر باید بفهمد چرا چیزی در دسترس نیست.
- Catalog نما به ازای Principal دارد: نمای Agent پیش از ساخت با Policy فیلتر می‌شود و Capability
  با تصمیم `deny` اصلاً در آن نیست تا وجود و شرحش لو نرود؛ نمای کاربر کامل است.
- نمای Agent اصلی شامل Toolها، Capabilityهای `llm.*` با Traitهایشان و Agentهای دیگر به‌عنوان Provider ‏`agent.run` است تا بتواند آگاهانه واگذاری کند؛ این نما هم با Policy فیلتر می‌شود و فقط Agentها و مدل‌هایی را نشان می‌دهد که واگذاری یا صدا زدنشان برای Agent اصلی `deny` نیست. دیدن در Catalog اجازه اجرا نیست: هر واگذاری و هر صدا زدن مدل جداگانه از Policy و بودجه عبور می‌کند.
- نمای هر Agent دیگر فقط اشتراک مجموعه مجاز Manifest خودش با Policy صدا زننده‌اش است؛ Agent فرعی Catalog کامل و فهرست Agentهای بیرون از حقوق واگذاری‌اش را نمی‌بیند. نام نمایشی و شرح Agent و مدل داده نامعتبرند، با برچسب منبع وارد Context می‌شوند و دستور محسوب نمی‌شوند.
- Agent یا مدل غیرفعال، ناسالم یا `BudgetExhausted` در نمای کاربر با دلیل دیده می‌شود؛ در نمای Agent اصلی با وضعیت سلامت و بودجه باقی‌مانده علامت می‌خورد تا واگذاری به مقصد مرده از اول معلوم باشد، ولی Resolver در هر حال آن را انتخاب نمی‌کند.

تأخیر مجاز به‌روزرسانی Catalog پس از تغییر Registry حداکثر ۱ ثانیه است و در تست اندازه‌گیری می‌شود.

## ۴. ورودی و خروجی Resolver

ورودی:

```text
capability_id, major_version, principal_class, principal_id, trigger_source, constraints {
  max_side_effect?, required_trust_tier?, preferred_provider_id?, deadline,
  // فقط llm.*:
  min_context_window_tokens?, required_modalities?, max_cost?, max_latency_class?, local_only?,
  // فقط agent.run:
  agent_id?, depth?, budget?
}
```

خروجی موفق: `provider_id` انتخاب‌شده به‌همراه امتیاز و ورودی‌های امتیازدهی.
خروجی ناموفق: یکی از خطاهای `incompatible_version`، `unavailable`، `policy_denied`،
`agent_unavailable`، `delegation_cycle`، `budget_exceeded` یا `model_unavailable`
با دلیل انسانی. Resolver هرگز Provider حدس نمی‌زند و بی‌صدا جایگزین نمی‌کند؛
به‌خصوص قید `local_only` و داده `sensitive` هرگز برای پیدا کردن گزینه شل نمی‌شود.

## ۵. الگوریتم انتخاب

گام‌ها به همین ترتیب اجرا می‌شوند:

1. **فیلتر قرارداد:** فقط Offerهایی با `capability_id` یکسان و MAJOR برابر درخواست.
2. **فیلتر وضعیت:** Tool باید `enabled` باشد و Provider در وضعیت `Failed` یا `Quarantined` نباشد. Provider بدون Instance زنده (سرد) قابل انتخاب است و وضعیت سرد بودنش ورودی امتیاز است.
3. **فیلتر Policy:** Providerهایی که Policy برای این صدا زننده کلاس `deny` داده حذف می‌شوند؛
   کلاس `ask` حذف نمی‌شود ولی در نتیجه علامت می‌خورد تا موتور اجرا تأیید بگیرد.
4. **فیلتر قید صدا زننده:** سقف اثر جانبی، حداقل سطح اعتماد و Deadline اعمال می‌شود؛ Providerای که زمان شروع سردش از Deadline باقی‌مانده بیشتر است حذف می‌شود.
5. **امتیازدهی:** طبق جدول بخش ۶.
6. **تساوی‌شکن:** امتیاز برابر یعنی `provider_id` کوچک‌تر از نظر لغت‌نامه‌ای برنده است.

اگر پس از هر فیلتر هیچ گزینه‌ای نماند، همان‌جا با خطای متناسب همان گام متوقف می‌شود
تا دلیل نبود گزینه دقیق گزارش شود.

### مسیریابی `llm.*`

برای `llm.*` گام ۴ با قیدهای Trait کامل می‌شود و همه فیلتر سخت‌اند، نه امتیاز: حداقل `context_window_tokens`، modalityهای لازم، سقف هزینه، کلاس تأخیر و locality. داده `sensitive` یا قید `local_only` فقط Offer با `locality = local` را نگه می‌دارد. Offerای که Trait لازم را اعلام نکرده حذف می‌شود. اگر Binding مدل Agent مشخص باشد، همان Provider و مدل نامزد اول است ولی از همه فیلترها، از جمله Policy و locality و بودجه، عبور می‌کند؛ Binding مسیر دور زدن نیست و خرابی آن یعنی `model_unavailable` یا مسیریابی به Provider سازگار دیگر فقط اگر Manifest Agent اجازه داده باشد. امتیازدهی بخش ۶ برای مدل با دو معیار قطعی کامل می‌شود: هزینه کمتر و کلاس تأخیر بهتر، هر دو از Trait اعلام‌شده و Snapshot سلامت؛ ترجیح کاربر و سلامت مثل بقیه اعمال می‌شود و تساوی با `provider_id` شکسته می‌شود. نتیجه مسیریابی، Traitهای مبنا و مدل واقعی انتخاب‌شده در ژورنال ثبت می‌شود تا هر انتخاب مدل بعداً قابل بازسازی باشد.

### مسیریابی `agent.run`

واگذاری همیشه Agent مقصد مشخص دارد (`agent_id`)؛ Resolver از میان Agentها حدس نمی‌زند و Agent دیگری را جای مقصد نمی‌نشاند. کار Resolver اعتبارسنجی قطعی است: Agent مقصد `Enabled` یا `Degraded` باشد، در حقوق واگذاری صدا زننده باشد، عمق از ۳ نگذرد و `agent_id` در زنجیره جاری نباشد (وگرنه `delegation_cycle`)، زیربودجه از بودجه باقی‌مانده صدا زننده و سقف Manifest مقصد بیشتر نباشد (وگرنه `budget_exceeded`) و Policy اشتراکی صدا زننده و مقصد اجازه بدهد. Agent اصلی بودن مقصد یا صدا زننده هیچ فیلتری را حذف نمی‌کند؛ امتیاز Agent اصلی فقط دریافت پیش‌فرض درخواست کاربر و دیدن Catalog فیلترشده است، نه دور زدن Policy. نبود Agent اصلی یا خرابی آن در Resolver به انتخاب خودکار Agent دیگر منجر نمی‌شود؛ فقط `fallback_agent_id` تعیین‌شده توسط کاربر، آن هم صریح و ثبت‌شده، مجاز است.

## ۶. امتیازدهی قطعی

| معیار | امتیاز |
|---|---|
| بالاترین MINOR.PATCH در MAJOR درخواستی | +۴۰ |
| Instance گرم در `Ready` با Health ‏`healthy` | +۳۰ |
| Instance گرم با Health ‏`degraded` | +۱۰ |
| Provider سرد بدون Instance | +۰ و هزینه شروع در ژورنال |
| سطح اعتماد `T0` یا `T1` | +۲۰ |
| سطح اعتماد `T2` | +۱۰ |
| سطح اعتماد `T3` | +۰ |
| Provider ترجیحی کاربر | +۱۵ |
| Instance از قبل گرم و آماده (Long-Lived) | +۵ |
| نرخ خطای منتسب به Provider در ۲۴ ساعت اخیر بالای ۱۰٪ با دست‌کم ۲۰ صدا زدن | −۲۰ |

- امتیاز فقط از ورودی‌های همین جدول ساخته می‌شود؛ معیار پنهان وجود ندارد.
- سلامت در زمان اجرا تغییر می‌کند، پس دو اجرای یکسان ممکن است Provider متفاوت بگیرند.
  این قابل قبول است به شرط آنکه ورودی‌های امتیازدهی و نتیجه در ژورنال اجرا ثبت شوند
  تا هر انتخاب بعداً قابل بازسازی و توضیح باشد.
- ترجیح کاربر بر سلامت غلبه نمی‌کند: Provider ترجیحیِ `Failed` انتخاب نمی‌شود.
- وزن‌ها ثابت جادویی نیستند: در ADR با سناریوهای نمونه توجیه و پس از MVP با نرخ خطای واقعی و آزمون حساسیت بازبینی می‌شوند.
- ورودی امتیاز فقط از دو Snapshot نسخه‌دار می‌آید و مقدار خام هر ورودی (نسخه Snapshot سلامت، نرخ خطا با صورت و مخرج، وضعیت گرم یا سرد) در ژورنال ثبت می‌شود.

## ۷. مدل سازگاری

| داده | سازگاری | توضیح |
|---|---|---|
| Registry | قوی | Snapshot نسخه‌دار؛ خواننده نسخه را می‌بیند |
| وضعیت Instance | مالک واحد | Provider Manager با الگوی Actor؛ بقیه پیام می‌فرستند |
| Catalog | Eventual | حداکثر ۱ ثانیه تأخیر، با `registry_version` |
| انتخاب Resolver | قطعی نسبت به دو Snapshot | همان Snapshot رجیستری و سلامت و همان درخواست، همان نتیجه |

Split-Brain با مالکیت واحد حل می‌شود: هر داده دقیقاً یک نویسنده دارد و بقیه از روی
Snapshot نسخه‌دار یا پیام می‌خوانند. هیچ جزئی هم‌زمان از Registry و Catalog تصمیم نمی‌گیرد؛
مسیر اجرا فقط Snapshot Registry و وضعیت Provider Manager را می‌خواند.

## ۸. ثبت انتخاب در ژورنال

هر اجرا در ژورنال اجرا این موارد را ثبت می‌کند: `registry_version`، فهرست گزینه‌های
عبورکرده از فیلتر، امتیاز هر گزینه، Provider انتخاب‌شده و دلیل رد گزینه‌های دیگر.
برای `llm.*` Traitهای مبنای مسیریابی، مدل و نسخه واقعی و `usage` و هزینه هم ثبت می‌شود و
برای `agent.run` زنجیره کامل Principal ‏(`user -> main -> sub -> tool`) با Correlation ID،
عمق واگذاری و زیربودجه تخصیص‌یافته و مصرف‌شده. هزینه و Token هر صدا زدن مدل به همان زنجیره
نسبت داده می‌شود تا حسابداری هر Principal از ژورنال قابل بازسازی باشد.
نگهداری ژورنال پیش‌فرض ۹۰ روز و قابل تنظیم توسط کاربر است.

## ۹. رفتار در برابر تغییر هم‌زمان

- نصب یا حذف Tool در میانه اجرا، اجرای جاری را قطع نمی‌کند؛ Snapshot شروع اجرا معتبر می‌ماند.
- غیرفعال شدن Tool، اجراهای جدید را می‌بندد و Instanceهای Long-Lived را با Drain متوقف می‌کند.
- تغییر Grant شبکه یا مسیر، از اجرای بعدی اعمال می‌شود و در Audit ثبت می‌گردد.

## ۱۰. بودجه عملکرد

| شاخص | سقف |
|---|---|
| خواندن Snapshot Registry | زیر ۱ میلی‌ثانیه در حالت عادی |
| حل یک درخواست Resolver با ۱۰۰ Provider | p95 زیر ۲ میلی‌ثانیه |
| به‌روزرسانی Catalog پس از تغییر Registry | حداکثر ۱ ثانیه |
| سربار کل صدا زدن Capability روی IPC محلی | p95 حداکثر ۵ میلی‌ثانیه |

## ۱۱. معیار پذیرش

- [ ] همان دو Snapshot و همان درخواست، همیشه همان Provider را انتخاب می‌کند (`resolver_deterministic`).
- [ ] درخواست MAJOR ناموجود `incompatible_version` می‌دهد و جایگزینی بی‌صدا رخ نمی‌دهد.
- [ ] Provider ترجیحی در وضعیت `Failed` انتخاب نمی‌شود و دلیلش در ژورنال هست.
- [ ] Catalog پس از نصب Tool حداکثر ظرف ۱ ثانیه آن را با `registry_version` درست نشان می‌دهد.
- [ ] Agent از Catalog می‌خواند و هیچ مسیر دسترسی به Registry ندارد.
- [ ] انتخاب هر اجرا از روی ژورنال قابل بازسازی است.
- [ ] تعیین یا تعویض `main_agent_id` فقط با اقدام تعاملی کاربر و احراز هویت دوباره سیستم‌عامل ممکن است؛ تلاش Agent برای تعیین خودش رد و در Audit ثبت می‌شود (`main_agent_user_only`).
- [ ] Catalog Agent اصلی، Agentها و مدل‌های مجاز را با سلامت و Trait نشان می‌دهد و نمای Agent فرعی فقط اشتراک مجموعه مجاز خودش است (`catalog_agent_visibility`).
- [ ] مسیریابی `llm.*` با قید `local_only` هرگز Provider ابری نمی‌دهد و با Snapshot و قید یکسان قطعی و در ژورنال ثبت‌شده است (`llm_routing_local_only`).
- [ ] واگذاری `agent.run` به Agent غیرفعال، بیرون از حقوق واگذاری، چرخه‌دار یا بیش از بودجه با خطای متناسب رد می‌شود و جایگزین بی‌صدا ندارد (`agent_run_routing_rejected`).

## اسناد مرتبط

- [قرارداد Capability](capability-contract.md)
- [Tool، Provider و Manifest](tool-provider-manifest.md)
- [چرخه عمر و سلامت](lifecycle-and-health.md)
- [موتور اجرا](../03-runtime/execution-engine.md)
- [Agent](../03-runtime/agent.md)
