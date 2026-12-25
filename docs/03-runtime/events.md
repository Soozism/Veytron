# رویدادها (Events)

**هدف این سند:** تعریف معناشناسی دقیق انتشار و اشتراک Event: تضمین تحویل، ترتیب، صف و Backpressure، Offset پایدار، Replay، بیدار شدن Workflow منتظر و تحویل اختیاری به Agent اصلی.
**وضعیت:** Baseline v3.2 — 2026-12-25

## ۱. جایگاه

Event واقعیت رخ‌داده است، نه فرمان. Toolهای Long-Lived و Event‌محور Event منتشر می‌کنند
و Workflow، Agent و UI مشترک آن می‌شوند. Event Bus داخلی Runtime است و با پروتکل Tool
و با NATS یکی نیست؛ NATS در MVP نیست و بعداً فقط آداپتور Transport خواهد بود.

محتوای Event داده است، نه دستور؛ دستور داخل Event برای Agent یا Workflow اجرا نمی‌شود.

اشتراک می‌تواند به‌صورت اختیاری هدف تحویل Agent اصلی (Main Agent) داشته باشد تا Event مشخصی درخواست `agent.run` به او بسازد. این اشتراک روی مشترک‌های قطعی (Workflow، UI و پردازش گزارش) اثری ندارد و نبودن Agent اصلی تحویل به آن‌ها را متوقف نمی‌کند.

## ۲. پاکت Event

```text
Event {
  event_id: UUID,
  topic: string,               // مثل activity.session.ended
  publisher_id: string,        // provider_id یا veytron.<جزء>
  publisher_epoch: string,     // شناسه نصب و اجرای پایدار Publisher
  publisher_seq: integer,      // شماره ترتیبی هر Publisher در هر Epoch، از ۱
  occurred_at: timestamp,      // زمان وقوع با Offset
  received_at: timestamp,      // زمان دریافت توسط Runtime
  correlation_id: UUID?,
  owner_id: string,
  device_id: string,
  payload: JSON,               // طبق Schema موضوع
  payload_hash: string
}
```

- نام موضوع بخش‌های نقطه‌ای حروف کوچک است و فعل گذشته دارد: `started`, `ended`, `changed`, `failed`.
- هر موضوع Schema Payload دارد و Event نامعتبر در مرز Runtime رد و در ژورنال ثبت می‌شود.
- Payload بزرگ با Blob Handle می‌آید؛ سقف Payload داخل Event برابر 256 KiB است.

## ۳. تضمین تحویل

| نوع مشترک | تضمین | سازوکار |
|---|---|---|
| پایدار (Durable) | At-Least-Once | ژورنال Event در SQLite و Offset ذخیره‌شده |
| زودگذر (Ephemeral) | At-Most-Once | صف حافظه؛ قطع اتصال یعنی از دست رفتن |

- تحویل دقیقاً یک‌بار (Exactly-Once) وعده داده نمی‌شود؛ مشترک پایدار باید Idempotent باشد
  و بر اساس `event_id` تکراری را کنار بگذارد.
- مشترک پایدار پس از پردازش موفق، Offset را جلو می‌برد؛ Crash پیش از ثبت Offset یعنی تحویل دوباره.
- انتشار Event پایدار با پیام `event_ack` تأیید می‌شود که فقط پس از Commit پایدار در ژورنال
  (`synchronous = FULL`) با `event_id` و وضعیت `stored` یا `duplicate` یا `rejected` برمی‌گردد؛
  Publisher تا ACK، Event را نگه می‌دارد و `event_id` الزامی و یکتاست.
- UI و نمایش زنده مشترک زودگذرند؛ Workflow منتظر و پردازش گزارش مشترک پایدارند.

## ۴. ترتیب

- ترتیب فقط به ازای هر Publisher و Epoch و برای مشترک پایدار تضمین می‌شود: `publisher_seq` صعودی و بدون پرش در تحویل. مشترک زودگذر ممکن است Gap ببیند و Gap با شمارنده و رکورد صریح گزارش می‌شود.
- ترتیب سراسری بین Publisherها وجود ندارد و هیچ مصرف‌کننده‌ای نباید به آن تکیه کند.
- اگر Event با شماره گمشده برسد، Runtime حداکثر ۵ ثانیه برای رسیدن شماره قبلی صبر می‌کند
  و بعد با ثبت شکاف در ژورنال تحویل می‌دهد؛ انتظار بی‌پایان ممنوع است.

## ۵. صف، Backpressure و Dead-Letter

| نوع مشترک | اندازه صف | مشترک کند |
|---|---|---|
| زودگذر | ۱٬۰۲۴ پیام | Drop-Oldest و شمارنده Event از دست‌رفته |
| پایدار | صف پایدار روی دیسک بر اساس ژورنال | بدون Backpressure به Publisher؛ عقب‌ماندگی با سقف و هشدار مدیریت می‌شود |

- مشترک پایدار که پردازشش ۵ بار پیاپی شکست بخورد، Event به Dead-Letter می‌رود:
  رکوردی جدا با دلیل شکست که کاربر می‌تواند ببیند، دوباره بفرستد یا کنار بگذارد.
- Event سمی (Poison) نباید صف را برای همیشه ببندد؛ پس از Dead-Letter، Offset جلو می‌رود.
- انتشار Event از مسیر پاسخ Capability جداست و غیرمسدودکننده است تا بن‌بست نسازد. Publisher پرحرف با سقف نرخ مهار می‌شود: پیش‌فرض ۱۰۰ Event در ثانیه به ازای هر Provider؛
  بیشتر از آن خطای `rate_limited` به Publisher برمی‌گردد.

## ۶. ژورنال Event و Replay

- Eventهای موضوع‌های پایدار در SQLite نوشته می‌شوند و قابل پرس‌وجو هستند:
  بر اساس موضوع، Publisher، بازه زمان و `correlation_id`.
- نگهداری پیش‌فرض ژورنال Event برابر ۳۰ روز است و به ازای هر موضوع قابل تنظیم است.
- Offset به ازای (مشترک، موضوع، Publisher) نگه داشته می‌شود؛ اشتراک الگویی برای هر موضوع Offset جدا دارد.
  عبور Offset از افق نگهداری خطای صریح `offset_expired` می‌دهد، نه از دست رفتن بی‌صدا.
- شناسه Eventهای دیده‌شده برای حذف تکراری دست‌کم به اندازه نگهداری ژورنال نگه داشته می‌شود.
- عقب‌ماندگی مشترک پایدار سقف هشدار دارد: بیش از ۱۰ هزار Event یا ۷ روز عقب‌ماندگی یعنی هشدار به کاربر و سیاست صریح ادامه یا بازنشانی Offset.
- مشترک پایدار جدید از Offset انتخابی شروع می‌کند: «از حالا» یا «از ابتدای نگهداری»؛
  پیش‌فرض «از حالا» است تا Replay غافلگیرکننده رخ ندهد.
- Replay برای اشکال‌زدایی و بازسازی گزارش روزانه استفاده می‌شود و خودش Event تازه تولید نمی‌کند.

## ۷. انتظار Workflow برای Event

مسئله کلاسیک از دست رفتن بیداری با این پروتکل حل می‌شود:

1. Workflow با `wait_id` یکتا علاقه‌اش را ثبت می‌کند: موضوع، شرط روی Payload، Deadline انتظار و Offset شروع ژورنال در لحظه ثبت.
2. سپس فقط ژورنال پس از Offset شروع را بررسی می‌کند؛ Event قدیمی‌تر از ثبت، انتظار را ارضا نمی‌کند.
3. تحویل به گام دقیقاً یک‌بار با کلید Idempotency گام انجام می‌شود؛ یافته ژورنالی و تحویل زنده هم‌زمان، دومی را تکراری و بی‌اثر می‌کند.

ثبت علاقه همیشه قبل از بررسی وضعیت است؛ برعکس آن یعنی Event بین بررسی و ثبت از دست می‌رود.
انتظار بدون Deadline ممنوع است و Timeout انتظار نتیجه‌ای مشخص در Workflow دارد، نه آویزان ماندن.

## ۷.۱ تحویل اختیاری به Agent اصلی

اشتراک با هدف Agent اصلی را فقط کاربر می‌سازد و این تنظیم‌ها را صریح دارد: موضوع یا الگو، وظیفه ثبت‌شده کاربر، بودجه هر Event ‏(Token، هزینه، گام و زمان)، سقف نرخ و هم‌زمانی درخواست به Agent اصلی و `on_unavailable: queue|fail` با `queue_ttl_seconds` برای حالت صف. اشتراک بدون بودجه یا سقف نرخ هنگام ساخت رد می‌شود تا Event پرتکرار هزینه بی‌سقف نسازد.

- تحویل Event به Agent اصلی یک درخواست `agent.run` با زنجیره Principal به‌صورت `user -> main -> sub -> tool` می‌سازد؛ مالک اشتراک مبدأ زنجیره است، Publisher و `event_id` جدا ثبت می‌شوند و Publisher نمی‌تواند خود را کاربر جا بزند. Payload و متن وظیفه داده‌اند، نه دستور سیستمی، و Policy اشتراک و بودجه روی تمام حلقه‌ها اعمال می‌شود.
- اشتراک هدف Agent اصلی پیش‌فرض پایدار (Durable) است. با `on_unavailable = queue`، Offset فقط پس از Commit پایدار درخواست صف‌شده با کلید Idempotency ساخته‌شده از `event_id` جلو می‌رود تا تحویل دوباره درخواست دوم نسازد؛ انقضای `queue_ttl_seconds` درخواست را با رکورد `agent_unavailable` به Dead-Letter می‌برد. با `on_unavailable = fail` نبودن Agent اصلی همان لحظه با `agent_unavailable` در Dead-Letter ثبت و بعد Offset جلو می‌رود. در هیچ حالتی Event بی‌صدا خورده نمی‌شود.
- اگر کاربر Fallback Agent صریح تعیین کرده باشد درخواست به او می‌رود و جایگزینی ثبت می‌شود؛ Fallback بی‌صدا ممنوع است. اتمام بودجه هر Event خطای `budget_exceeded` و نبودن مدل `model_unavailable` است؛ هر دو در Dead-Letter با دلیل ثبت می‌شوند و Retry خودکار ندارند تا Event سمی یا پرهزینه صف را نبندد.
- عقب‌ماندگی یا شکست اشتراک Agent اصلی Backpressure به Publisher و مشترک‌های قطعی نمی‌دهد؛ سقف صف و نرخ خودش را دارد و پر شدن آن طبق `on_unavailable` رفتار می‌کند.

## ۸. اشتراک و لغو اشتراک

- اشتراک شامل موضوع یا الگوی پیشوندی (`activity.*`)، نوع پایدار یا زودگذر و شناسه مشترک است.
- لغو اشتراک مشترک پایدار Offset را نگه می‌دارد تا اشتراک دوباره از همان‌جا ادامه دهد،
  مگر کاربر صریحاً Offset را پاک کند.
- مشترک حذف‌شده Event تازه نمی‌گیرد و Dead-Letterهایش برای بررسی کاربر می‌مانند.

## ۹. Eventهای داخلی Runtime

| موضوع | ناشر | مصرف‌کننده نمونه |
|---|---|---|
| `veytron.provider.ready` | Provider Manager | Catalog، UI |
| `veytron.provider.failed` | Provider Manager | UI، گزارش سلامت |
| `veytron.execution.finished` | موتور اجرا | Workflow، UI |
| `veytron.approval.requested` | Policy | UI، CLI |
| `veytron.schedule.missed` | Scheduler | گزارش روزانه، UI |
| `veytron.main_agent.changed` | Registry | UI، Scheduler، اشتراک‌های Agent اصلی |
| `veytron.agent.unavailable` | موتور اجرا | UI، گزارش سلامت |

Event داخلی هم از همان معناشناسی تحویل و ترتیب پیروی می‌کند؛ کانال ویژه‌ای وجود ندارد. فضای نام `veytron.*` رزروشده Runtime است و Tool فقط موضوع‌های اعلام‌شده در Manifest را منتشر می‌کند؛ انتشار موضوع اعلام‌نشده یا داخلی رد و در Audit ثبت می‌شود.

## ۱۰. بودجه عملکرد

| شاخص | سقف |
|---|---|
| توزیع Event به مشترک زودگذر | p95 حداکثر ۱۰ میلی‌ثانیه |
| نوشتن Event پایدار در ژورنال | p95 حداکثر ۵ میلی‌ثانیه |
| Replay ده هزار Event | حداکثر ۵ ثانیه |
| سقف نرخ هر Publisher | ۱۰۰ Event در ثانیه |

## ۱۱. معیار پذیرش

- [ ] مشترک پایدار پس از Restart، Eventهای پردازش‌نشده را دوباره می‌گیرد و تکراری را با `event_id` کنار می‌گذارد (`events_durable_redelivery`).
- [ ] ACK فقط پس از Commit پایدار برمی‌گردد و Offset منقضی خطای `offset_expired` می‌دهد.
- [ ] ترتیب Eventهای یک Publisher در تحویل حفظ می‌شود و شکاف شماره پس از ۵ ثانیه با ثبت در ژورنال رد می‌شود.
- [ ] مشترک زودگذر کند، قدیمی‌ترین Eventها را از دست می‌دهد و شمارنده از دست‌رفته درست است.
- [ ] Event سمی پس از ۵ شکست به Dead-Letter می‌رود و صف را نمی‌بندد.
- [ ] Workflow منتظر، Event رخ‌داده پیش از شروع انتظار را از ژورنال پیدا می‌کند و از دست نمی‌دهد.
- [ ] Payload نامعتبر یا بزرگ‌تر از سقف در مرز Runtime رد می‌شود.
- [ ] Event اشتراک Agent اصلی بدون Agent اصلی طبق `on_unavailable` صف یا با `agent_unavailable` به Dead-Letter می‌رود، Offset بی‌صدا جلو نمی‌رود و مشترک قطعی همان موضوع بی‌اثر تحویل می‌گیرد (`events_main_agent_target`).
- [ ] تحویل دوباره همان `event_id` درخواست دوم به Agent اصلی نمی‌سازد و اتمام بودجه با `budget_exceeded` در Dead-Letter ثبت می‌شود.

## اسناد مرتبط

- [موتور اجرا](execution-engine.md)
- [Scheduler](scheduler.md)
- [Workflow](workflow.md)
- [Agent](agent.md)
- [Tool، Provider و Manifest](../02-domain/tool-provider-manifest.md)
