# facelight — design

## Stage 2: control mode (default since 17.12.2026)

No virtual camera. Apps use the real camera as usual; facelight only drives the camera's own
controls while some app is using it. Code: `control.rs` (loop), `usage.rs` (who uses the camera),
`analyze.rs` + `turbo.rs` (frames → faces), `ae_roi.rs` (ROI controller, held controls, restore).

```
 PipeWire registry: links camera node → other nodes ─┐
 inotify on /dev/videoN → scan /proc/*/fd ───────────┴─► UsageTracker (on 0.4 s / off 1.0 s)
                                                              │ session start / stop
 camera PipeWire node ─► second consumer "<name>.analyzer" ─► ~4 frames/s copied, rest returned
                                                              ▼
                     analysis thread: MJPEG at 1/4–1/8 (libjpeg-turbo) or sampled YUY2 → YuNet
                                                              ▼
                     RoiController (EMA, dead zones, ≤3 Hz) ─► facelight-roi thread ─► UVC ROI
```

**Usage detection.** "In use" = a PipeWire link from the camera node to a node that is not our
analysis stream, or another process (not pipewire/wireplumber, not us) holding the device node
open. Both are event driven: registry events, and inotify `IN_OPEN`/`IN_CLOSE_*` on the device
node waking a `/proc/*/fd` scan (re-checked every 3 s only while someone holds it). The debounce
ignores probes shorter than 0.4 s and stream restarts shorter than 1 s. Idle: no timer is armed,
nothing is open (measured: 0 CPU ticks over 10 s).

**Frames without disturbing the app.** PipeWire shares a running video source between
consumers. The analysis stream connects only after an app has started the camera, offers no
format (it takes whatever the app negotiated, any size; MJPEG and YUY2 are analysed) and needs
`media.type=Video` — without it WirePlumber answers "target not found" (this, not buffer
negotiation, was why earlier PipeWire capture attempts of this camera failed). It is not
`node.passive`: a passive link stays paused on PipeWire 1.6. Our own link is excluded from the
usage count, so the session still ends when the app leaves. Frames are dequeued and returned in
the same callback; only when an analysis is due and the worker is idle is one frame copied.
If no frames are available (an app holds `/dev/videoN` directly, unsupported format), the
camera meters a centred 50 % × 60 % window; logged once per session.

**Camera controls held for a session** (`V4l2RoiDevice`, opened for controls only):
- ROI rectangle + the AE bit of `region_of_interest_auto_ctrls` (unchanged from the MVP);
- `exposure_dynamic_framerate = 0` (`--lock-fps`, default on). Root cause of the 20 fps seen in
  calls: with 1 the camera stretches exposure past 33 ms in dim light (measured 20.8 fps → 29.3 fps
  on the same scene). This camera has no gain control, so the exposure limit is all there is;
  in very dim light the picture gets darker instead of slower.
- Every held control has a `restore` value: the value found before the session, or the value from
  the record of a crashed run (`plan_locks`). Restore paths cover all of them: session end, Drop,
  SIGINT/SIGTERM, panic hook, and `--reset-roi` reading `$XDG_RUNTIME_DIR/facelight/<name>.roi-device`
  (now also `ctrl <id> <value>` lines), which the service runs as `ExecStopPost`.

**Anti-"breathing".** Only one regulator acts on brightness: the camera's AE. facelight moves its
metering window slowly (EMA 0.3 s, ≥5 % centre / 15 % size dead zones, ≤3 writes/s, 1.5 s hold on
face loss). There is no digital gain in control mode, so there is nothing to fight it.

**Tried and rejected (A/B on this camera).** `brightness` is an offset (crushes blacks);
`contrast` 28/24 lowers the white point to 242/226 and lifts blacks — fewer "255" pixels but no
detail recovered, just haze; `backlight_compensation` is a coarse global exposure shift. None is
changed. Digital processing (local tone, temporal denoise, AWB) is not part of control mode;
it would need the virtual camera.

**Measured (17.12.2026, backlit desk, 1280x720 MJPEG consumer through PipeWire, 300 frames).**
Without facelight: consumer 30.1 fps, face 0.22 (median luma, inner face). With facelight: consumer
30.1 fps, face 0.33–0.34 (+0.6 EV, from the sensor), clipped share unchanged (1.7–1.9 % right third),
facelight 4.4–6.2 % of one core during the session (analysis ≈10 ms × 3.8/s), 0 when idle.
The camera's AE target on the face region is ≈0.35–0.5 depending on the scene; facelight does not
push beyond what the camera's AE does.

---

# Virtual mode (`--mode virtual`, MVP design, in Russian)


## Конвейер
```
/dev/video0 (V4L2 mmap) ─► MJPG→RGBA (zune-jpeg) ─► [кроп+масштаб, только с Center Stage] ─► RGBA→I420 ─► relight (LUT по Y)
      ▲                         │                                                               ├─► I420→YUYV ─► write() в v4l2loopback
      │ открывается только      └─► миниатюра 224 px ─► YuNet (поток) ─► framer / relight / ROI  └─► или PipeWire-узел (--sink pipewire)
      │ при наличии зрителя                                                   │
      └──────────── камера: VIDIOC_S_EXT_CTRLS region_of_interest_* ◄── поток facelight-roi (≤3 Гц)
```
Без Center Stage кадр идёт без ресемплинга: камера отдаёт 1280x720, это и есть выход.
Захват по умолчанию — напрямую V4L2 mmap (`capture_v4l2.rs`, fd в главном цикле): через PipeWire 1.6.12 эта камера
не захватывается ни одним клиентом («mix use buffers failed: -22», см. MVP-REPORT, живой тест 2). PipeWire-захват — опция.
Порядок: STREAMON → открыть ROI (DEF теперь = область режима, маппинг точный) … STREAMOFF → вернуть ROI.

## Открытие камеры по требованию (v4l2loopback 0.15.4)
Выбранный механизм: событие **`V4L2_EVENT_PRI_CLIENT_USAGE`** (`0x08000000 + 0x08E00000 + 1`), прочитано в исходнике
v4l2loopback v0.15.4 (`v4l2loopback.c`: `client_usage_queue_event`, `vidioc_streamon/streamoff`, `v4l2_loopback_close`).
- Модуль шлёт событие продюсеру, когда читатель делает STREAMON/STREAMOFF захвата, закрывает дескриптор или начинает
  `read()`. Значение `count` — 0 или 1 (в 0.15 поток захвата один: «занят ли токен захвата»).
- facelight открывает устройство (`O_RDWR|O_NONBLOCK`), проверяет `driver == "v4l2 loopback"` (в настоящую камеру
  никогда не пишем), ставит формат OUTPUT YUYV 1280x720, 30 fps, BT.601 limited, и пишет **один** кадр-заглушку
  (тёмно-серый). Первый `write()` захватывает токен вывода; с `exclusive_caps=1` устройство с этого момента объявляет
  CAPTURE и видно приложениям как камера «Facelight Camera». Дескриптор держим открытым весь срок службы.
- Подписка `VIDIOC_SUBSCRIBE_EVENT` с `SEND_INITIAL`; поток `facelight-usage` спит в `poll(POLLPRI)` (0 % CPU) и
  передаёт число читателей в главный цикл PipeWire через `pw::channel`.
- count > 0 → отменить таймер простоя, подключить поток захвата PipeWire к камере, включить «насос» заглушки:
  таймер 1/fps пишет заглушку, только если реального кадра не было > 250 мс (старт камеры ~0,5–1 с, пропадание камеры) —
  приложения не ловят таймаут. count = 0 → выключить насос, через `idle` (3 с) отключить камеру
  (приложения часто переоткрывают камеру сразу).
- В простое: ни одного кадра не пишется, камера закрыта (светодиод не горит), процесс спит — ~0 CPU, память ~20–40 МБ.
- Событию одному не верим: в 0.15.4 начальное значение подписки вычисляется до постановки в очередь и может обогнать
  параллельный STREAMOFF (ревью). Поток перепроверяет реальное состояние (UNSUBSCRIBE + SUBSCRIBE с SEND_INITIAL —
  два ioctl) через 0,5 с после каждого события и раз в 3 с. Главный цикл реагирует только на смену «смотрят/нет», а если
  читателей 0, камера открыта и таймер простоя не взведён — взводит его: камера закроется в любом случае.
- **Требуется v4l2loopback ≥ 0.15** (`/sys/module/v4l2loopback/version`, проверяют и facelight, и install.sh): в 0.13.x
  `read()`-читатели не порождают событие, камера бы не включилась. Нет события → служба не стартует с понятной ошибкой:
  держать камеру включённой всегда нельзя (приватность), поэтому фолбэка «всегда вкл» нет намеренно.
- v4l2-relayd (Intel/Canonical) решает ту же задачу; его исходник сверить не удалось (репозиторий не нашёлся), механизм
  выше выведен из кода самого модуля.

Выход PipeWire (`--sink pipewire`) остался от autoframe: там «по требованию» родное — состояние Streaming выходного узла.

### Важный риск для Discord (проверить в живом тесте)
`pw-cli ls Node` на этой машине показывает узел `discord-camera` класса `Stream/Input/Video`: нативный Discord берёт
камеру **через PipeWire**, а не напрямую V4L2. WirePlumber создаёт PipeWire-узлы для V4L2-устройств при их появлении (udev),
а устройство с `exclusive_caps=1` в этот момент ещё OUTPUT-only (facelight не запущен) → узла «Facelight Camera» в PipeWire
может не быть, и Discord его не покажет. Варианты по порядку:
1. `facelight --sink pipewire` — родной PipeWire-узел «Facelight Camera», on-demand из коробки (проверить первым, если
   v4l2-камеры нет в списке Discord).
2. Перезапуск WirePlumber после старта facelight (`systemctl --user restart wireplumber`) — проверить, появится ли узел.
3. `exclusive_caps=0` — устройство всегда объявляет CAPTURE+OUTPUT, WirePlumber видит его сразу; Chromium-приложения,
   берущие V4L2 напрямую, такие устройства не любят. Если PipeWire откроет его без продюсера, STREAMON вернёт EIO.
Следующий шаг после теста: выход в оба приёмника одновременно (`--sink both`), если нужны и V4L2-, и PipeWire-приложения.

## Экспозиция по лицу (ae_roi.rs)
- Узел управления: `--v4l2-control-device` > `camera_usb_id` (VID:PID через sysfs, узел с `index 0`, драйвер uvcvideo) >
  `/dev/videoN` выбранного PipeWire-узла (`object.path = v4l2:/dev/video0`) > первая UVC-камера. Поиск — только sysfs.
- Возвращается значение, найденное до нас, если оно покрывает DEF (заводское (0,0)/2596x1948), иначе DEF
  (DEF у UVC зависит от режима). Иначе после сбоя — значение из записи в `$XDG_RUNTIME_DIR`.
- Дескриптор открывается **только для контролов** и только на время захвата (в простое камера может уснуть).
  Проверки при открытии: CAPTURE, не loopback, контрол `region_of_interest_rectangle` есть, DEF/MIN/MAX
  (`V4L2_CTRL_WHICH_*_VAL`; MIN/MAX необязательны), бит AE в маске `region_of_interest_auto_ctrls`.
  Нет контролов или ioctl упал → одна строка в журнал, дальше работа без ROI.
- Маппинг кадр → сенсор (`SensorMap`): сенсор = прямоугольник по умолчанию (у Luxvisions (0,0)/2596x1948);
  модель `center-crop` (масштаб `min(SW/fw, SH/fh)`, излишек обрезан поровну; 16:9 из 4:3 → полосы сверху/снизу) или
  `stretch`; поправки `roi_offset_x/y` (пиксели сенсора) и `roi_scale` (вокруг центра сенсора). Затем клиппинг:
  не меньше MIN, не больше сенсора, сдвиг внутрь без сжатия. Покрыто тестами, включая геометрию этапа 0.
- Контроллер (`RoiController`): объединение главных лиц, EMA (τ 0,3 с), окно = bbox × 1,35; запись не чаще 3 Гц и только
  при смещении центра > 5 % ширины сенсора или изменении размера > 15 %; без лица дольше 1,5 с — центр 50 % × 60 % кадра.
  При старте без лица сразу центр. `auto_ctrls` = текущее | 0x1 (другие биты не трогаем).
- Запись — в потоке `facelight-roi` (USB control transfer занимает миллисекунды, видео не ждёт), команды сливаются
  (важен только последний прямоугольник). Ошибка записи → ROI выключен до конца сеанса, одна строка в журнал.
- Возврат к умолчанию **всегда**: остановка захвата, Drop, SIGINT/SIGTERM (маска SIGINT/SIGTERM ставится в начале `run()`
  до запуска любых потоков, сигналы забирает только signalfd главного цикла → `stop_capture`), паника (release собран с
  `panic=abort`: hook сначала закрывает «шлюз» записи — флаг + мьютекс, под которым идёт каждый ioctl воркера, ждёт запись
  в полёте — и только потом сбрасывает ROI), падение/SIGKILL (`ExecStopPost=facelight --reset-roi`).
- Какую камеру сбрасывать: перед первой записью путь узла пишется в `$XDG_RUNTIME_DIR/facelight/<name>.roi-device`,
  удаляется после успешного возврата. `--reset-roi` берёт этот файл; нет файла — узел из конфига (`v4l2_control_device`/
  `camera_usb_id`); выбран `source` без явного узла — ничего не трогает; иначе первая UVC-камера. ExecStopPost запускается
  без аргументов, как ExecStart, поэтому читает тот же конфиг и то же имя экземпляра.

## Ресурсы и стабильность
- Потоки: главный цикл PipeWire, YuNet, `facelight-roi` (на время захвата), `facelight-usage` (спит в poll).
- Перезапуск: потеря PipeWire или устройства → выход с кодом 1 → systemd `Restart=on-failure` (5 попыток за 120 с).
  Камера пропала во время звонка → повтор каждые 2 с (из autoframe), зритель тем временем получает заглушку.
- Служба: Nice 5, IO idle, CPUQuota 80 %, MemoryMax 400M, только AF_UNIX, NoNewPrivileges, MemoryDenyWriteExecute.
- Relight (из autoframe) оставлен, сила 0.35: камера уже экспонирует по лицу, цифра добирает остаток и сама отпускает,
  когда лицо стало светлым (открытая петля: замер до кривой).

## Не сделано в MVP (этап 2+)
Шумодав, локальный тон, баланс белого с защитой кожи, анти-«дыхание» двух регуляторов, 1080p-выход, `--sink both`,
переключатель в панели Omarchy, ужесточение песочницы (ProtectSystem/ProtectHome в user-юните).
