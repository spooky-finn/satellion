# Архитектура WalletConnect в Satellion

Satellion подключается к dApp как кошелёк WalletConnect v2. WebView получает запросы через Reown WalletKit, показывает подключение и передаёт параметры операций в Rust через Tauri IPC. Rust проверяет запрос, формирует данные для предпросмотра, открывает системное подтверждение и подписывает операцию ключом активного Ethereum-аккаунта. WalletKit возвращает dApp результат через relay, а подписанную транзакцию Rust отправляет напрямую в Ethereum JSON-RPC.

## Компоненты и границы доверия

| Компонент | Ответственность | Код |
| --- | --- | --- |
| Svelte WebView | Показывает подключение, разрешения по сетям и предпросмотр операции из Rust. Диалог управляет действиями пользователя, а отдельные компоненты отображают список подключений и детали запроса. | [Диалог](../../../../../src/routes/ethereum/view/WalletConnect.svelte), [подключения](../../../../../src/routes/ethereum/view/WalletConnectOverview.svelte), [предпросмотр](../../../../../src/routes/ethereum/view/WalletConnectReview.svelte) |
| WalletConnectVM | Управляет состояниями подключения и рассмотрения запроса, вызывает Tauri IPC и привязывает ответ Rust к текущему запросу. | [WalletConnectVM](../../../../../src/routes/ethereum/view_model/walletconnect.svelte.ts) |
| WalletKit и WalletConnect Core | Ведут pairing и relay-сессии. Ключи канала и состояние SDK хранятся в памяти WebView. | [Relay](../../../../../src/routes/ethereum/walletconnect/relay.ts), [разбор протокола](../../../../../src/routes/ethereum/walletconnect/protocol.ts) |
| Rust | Команды Tauri принимают IPC-вызовы. Подготовка связывает проверенное действие с предпросмотром. Модуль подтверждения проверяет актуальность разрешения и исполняет действие после согласия пользователя. | [Команды](../walletconnect.rs), [подготовка](../walletconnect/request.rs), [подтверждение и исполнение](../walletconnect/approval.rs), [состояние запросов](../walletconnect/state.rs) |
| Ethereum RPC | Возвращает состояние сети и оценку газа, принимает подписанную транзакцию. При подготовке и исполнении транзакции Rust сверяет `eth_chainId` с ID сети из запроса. | [Проверка RPC](../provider.rs), [отправка](../submission.rs) |

Метка домена в WebView строится из WalletConnect Verify. `INVALID` и `isScam` отклоняются, а домен без подтверждения отображается как непроверенный. Если при подключении и при запросе получены два разных подтверждённых домена, запрос отклоняется. Для доступа WebView к relay и Verify действуют ограничения CSP. [Проверка домена](../../../../../src/routes/ethereum/walletconnect/protocol.ts), [CSP](../../../../tauri.conf.json)

## Сети и настройки

Интеграция использует namespace `eip155`. Булевый параметр `eth.walletconnect_testnets` выбирает одну из двух пар сетей. [Реестр сетей](../walletconnect/settings.rs)

| Режим | Сеть и ID | RPC |
| --- | --- | --- |
| Основной | Ethereum `1` | `eth.rpc_url` |
| Основной | Base `8453` | `https://mainnet.base.org` |
| Тестовый | Sepolia `11155111` | `https://ethereum-sepolia-rpc.publicnode.com` |
| Тестовый | Base Sepolia `84532` | `https://sepolia.base.org` |

`eth.walletconnect_project_id` задаёт Project ID для подключения WalletKit. При пустом значении Rust использует встроенный ID. При включённом Tor или Anvil WalletConnect недоступен. [Конфигурация](../config.rs), [проверка режима](../walletconnect/settings.rs)

## Подключение dApp

1. При открытии WalletConnect на экране Ethereum WebView через `walletconnect_settings` получает Project ID, доступные сети и методы. Пользователь вставляет `wc:`-ссылку из dApp. Перед `pair` WebView проверяет формат WalletConnect v2, параметры relay и срок действия ссылки, если он указан.
2. `session_proposal` принимается только для ожидаемого pairing topic. В режиме ожидания предложения действует таймер 45 секунд. WalletKit строит namespaces из предложения dApp и возможностей кошелька. WebView показывает домен, активный адрес и методы отдельно для каждой сети согласованной сессии.
3. После согласия пользователя WalletKit вызывает `approveSession` и получает session topic. Затем `walletconnect_authorize` сохраняет в Rust разрешение с этим topic, адресом и методами для каждой сети. Rust проверяет совпадение адреса с активным Ethereum-аккаунтом. WebView добавляет dApp в список подключений после успешной записи разрешения, а при ошибке пытается отключить relay-сессию. [Поток подключения](../../../../../src/routes/ethereum/view_model/walletconnect.svelte.ts), [разрешения в Rust](../walletconnect/state.rs)

```mermaid
sequenceDiagram
    participant D as dApp
    participant R as WalletConnect Relay
    participant W as WebView и WalletKit
    participant B as Rust
    D->>W: Пользователь вставляет wc URI
    W->>R: pair по URI
    D->>R: session_proposal
    R->>W: Предложение с pairing topic
    Note over W: Пользователь подтверждает подключение
    W->>R: approveSession
    R-->>D: Согласованные namespaces и аккаунт
    W->>B: walletconnect_authorize с session topic и разрешениями
    B-->>W: Разрешение записано
```

Pairing topic связывает ссылку с предложением. Session topic идентифицирует уже согласованное подключение и используется для последующих запросов и ответов.

## Запрос, подтверждение и исполнение

```mermaid
sequenceDiagram
    participant D as dApp
    participant R as WalletConnect Relay
    participant W as WebView и WalletKit
    participant B as Rust
    participant E as Ethereum RPC
    D->>R: session_request
    R->>W: topic, id, сеть и JSON-RPC запрос
    W->>B: walletconnect_prepare
    opt Транзакция
        B->>E: Проверка сети и оценка исполнения
        E-->>B: Данные для проверки и лимита комиссии
    end
    B-->>W: WalletConnectReview
    Note over W: Пользователь выбирает системное подтверждение
    W->>B: walletconnect_approve с локальным handle
    Note over B: Системный диалог и проверка исходной сессии
    opt Отправка транзакции
        B->>E: Pending nonce и отправка подписанной транзакции
        E-->>B: Хеш транзакции
    end
    B-->>W: Подпись, хеш транзакции, null или ошибка
    W->>R: respondSessionRequest с исходным id
    R-->>D: Ответ JSON-RPC
```

WebView проверяет наличие сессии в SDK и право вызывать метод в указанной сети. `walletconnect_prepare` получает `topic`, `id`, локальный `handle`, сеть, метод, JSON-параметры и срок действия. Срок ограничен сроком сессии SDK. Если dApp не указал срок для запроса, WebView использует срок, установленный SDK до постановки запроса в очередь. Rust повторно проверяет аккаунт, сеть, метод, срок и уникальность ID в рамках разрешения. Объём JSON-параметров ограничен 128 КиБ, срок запроса в Rust ограничен семью сутками. [Формат запроса](../../../../../src/routes/ethereum/walletconnect/protocol.ts), [проверки Rust](../walletconnect/request.rs), [повторные запросы](../walletconnect/state.rs)

В Rust одновременно хранится один запрос на рассмотрении. Он проходит состояния `Preparing`, `Ready`, `Confirming` и `Executing`. В `Ready` подготовленное действие и данные предпросмотра хранятся вместе. `walletconnect_approve` принимает только локальный `handle` и показывает системный диалог на основе того же предпросмотра, который получил WebView. Перед каждой страницей и после последней Rust проверяет срок запроса и отзыв доступа к сессии или разрешения dApp. WebView создаёт новый `handle` для каждого экземпляра запроса и использует его при подтверждении и отмене. Если dApp повторно использует JSON-RPC ID, действия для старого запроса не затрагивают новый. [Состояния](../walletconnect/state.rs), [текст подтверждения](../walletconnect/review.rs), [системный диалог](../../../native_approval.rs)

Перед исполнением Rust проверяет исходную сессию кошелька, адрес подписанта и неизменность RPC. Одноразовое подтверждение расходуется под блокировкой сессии. Запрос остаётся доступен для отмены до завершения отправки, а Rust следит за сроком действия запроса до получения ответа RPC. Транзакции WalletConnect и обычные Ethereum-переводы используют общую очередь, которая сериализует чтение pending nonce, подпись и отправку. Если dApp указал nonce, он должен совпасть с актуальным. При отправке хеш от RPC сверяется с хешем подписанного конверта. [Исполнение WalletConnect](../walletconnect/approval.rs), [защита подписи](../../../session/session_keeper.rs), [очередь отправки](../submission.rs), [проверка хеша](../provider.rs)

Rust возвращает типизированный результат `rejected`, `expired`, `signature`, `chain_switched`, `submitted` или `broadcast_uncertain`. WalletKit отправляет успешный результат или ошибку с исходным JSON-RPC ID. Отказ пользователя в WebView вызывает `walletconnect_reject`, а dApp получает код `4001`. Тот же код возвращается при отмене в системном диалоге. Если хеш транзакции уже получен, но ответ dApp не доставлен, WebView сохраняет хеш и сообщает об ошибке доставки. При неопределённом результате отправки Rust возвращает отдельный тип результата с хешем подписанной транзакции, который WebView показывает для проверки перед повтором. [Ответы dApp](../../../../../src/routes/ethereum/view_model/walletconnect.svelte.ts), [отправка](../submission.rs)

## Поддерживаемые операции

| Метод | Что проверяет и показывает кошелёк | Результат для dApp |
| --- | --- | --- |
| `eth_sendTransaction` | EIP-1559, адрес отправителя, сеть, получатель и данные вызова. Rust симулирует транзакцию и рассчитывает верхнюю границу комиссии исполнения. Для Base отдельное уведомление указывает на возможную плату за данные L1. | Хеш отправленной транзакции |
| `personal_sign` | Адрес подписанта и читаемый ASCII-текст до 1024 байт. Подтверждение показывает текст и точные байты. | Подпись EIP-191 |
| `eth_signTypedData_v4` | EIP-712, включая `domain.chainId`, схему и значения. Для типов, распознанных как разрешение на расходование, требуется адрес контракта проверки. | Подпись хеша EIP-712 |
| `wallet_switchEthereumChain` | Целевая сеть должна входить в разрешённые сети dApp. | `null`, затем событие `chainChanged` для сессии |

Набор методов задан в [парсере запросов](../walletconnect/request.rs). Отдельный поток `session_authenticate` отклоняется WalletKit-обработчиком в [модуле relay](../../../../../src/routes/ethereum/walletconnect/relay.ts).

### Переводы, вызовы контрактов и мост Across

Для `eth_sendTransaction` Rust показывает отдельный предпросмотр перевода ETH без calldata на адрес без кода, вызовов `approve` и `transfer` для известных ERC-20 и поддерживаемых депозитов Across. У `approve` он показывает spender и allowance, а у `transfer` — получателя и сумму токенов. Для других вызовов развёрнутых контрактов используется общий предпросмотр, в том числе при пустой calldata. Вызов с calldata на адрес без кода отклоняется.

Общий предпросмотр показывает сеть, адрес контракта, сумму ETH, верхнюю границу комиссии исполнения, размер и хеш Keccak-256 calldata, а также селектор при наличии первых четырёх байтов. Для канонической calldata с селектором `approve(address,uint256)` он показывает возможный адрес оператора и исходное числовое значение без предположений о стандарте токена. Полная calldata доступна в WebView.

После оценки газа и фиксации nonce кошелёк запрашивает `eth_simulateV1` для сформированной транзакции и показывает распознанные события переводов и разрешений. Если RPC не предоставляет симуляцию, интерфейс сообщает об этом. События могут быть неполными или поддельными, поэтому общий вызов требует отдельного подтверждения риска. На Base и Base Sepolia кошелёк отдельно оценивает комиссию за данные L1 через GasPriceOracle. При недоступной оценке системный диалог требует подтвердить, что сумма этой комиссии неизвестна. [Симуляция](../walletconnect/effects.rs), [оценка комиссии](../walletconnect/transactions.rs)

Системный диалог показывает домен, сохранённый при подключении dApp, и состояние проверки WalletConnect для запроса. При неопределённом результате отправки dApp получает хеш в данных ошибки. Кошелёк сохраняет недавние хеши в памяти до закрытия приложения. При совпадении сети, аккаунта, адреса назначения, суммы и calldata новый запрос показывает предыдущий хеш и требует отдельно подтвердить риск повторной отправки. [Домен сессии](../walletconnect/state.rs), [повторная отправка](../walletconnect/retry.rs)

Для Across разрешены `deposit`, `depositV3` и `depositNative` на адресах SpokePool и Periphery из реестра в коде, в пределах выбранной пары сетей. Rust декодирует фактическую calldata, проверяет адрес возврата, активы, направление и суммы. Поддерживаются депозиты с пустым `message`. Подтверждение показывает конечного получателя, сеть, сумму отправки и заявленную сумму получения. dApp запрашивает подпись и отправку через WalletConnect, а исполнение моста начинается в контракте после отправки транзакции в исходную сеть. [Предпросмотр транзакций](../walletconnect/transaction_review.rs), [проверки Across](../walletconnect/across.rs)

## Отзыв разрешений и очистка

- **Отказ и истечение срока запроса.** WebView отсчитывает срок для конкретного запроса. По истечении срока он убирает запрос из интерфейса и отменяет его в Rust. Если подтверждение уже выполняется, WebView ожидает его результат, чтобы сохранить хеш принятой транзакции. [Обработка срока в WebView](../../../../../src/routes/ethereum/view_model/walletconnect.svelte.ts), [отмена подготовки](../walletconnect/request.rs)
- **Отключение dApp.** При ручном отключении, удалении сессии или истечении её срока WebView удаляет подключение и вызывает `walletconnect_disconnect`. Rust отзывает разрешение и отменяет связанный запрос. Отзыв прерывает ожидание RPC при подготовке и останавливает отправку, если это ещё возможно. [Состояние разрешений](../walletconnect/state.rs), [отправка](../submission.rs)
- **Блокировка кошелька.** Программная или системная блокировка синхронно отзывает доступ к Rust-сессии даже при занятой блокировке `SessionKeeper`. WebView сбрасывает WalletKit и игнорирует запоздавшие ответы старого клиента. Истечение времени бездействия также завершает сессию кошелька. [Отзыв доступа](../../../session/session_keeper.rs), [сброс WebView](../../../../../src/routes/ethereum/view_model/walletconnect.svelte.ts)
- **Аккаунт и настройки.** Смена Ethereum-аккаунта или изменение настроек, от которых зависит WalletConnect, очищает локальные разрешения. При обычном сбросе WebView пытается уведомить dApp перед закрытием relay. При включении Tor relay закрывается без уведомления. [Команды аккаунта и конфигурации](../../../commands.rs), [закрытие relay](../../../../../src/routes/ethereum/walletconnect/relay.ts)

## Проверки при изменении интеграции

Команды запускаются из корня репозитория.

```bash
pnpm check
node --test tests/walletconnect-relay.test.mjs
cargo test --manifest-path src-tauri/Cargo.toml --locked --lib walletconnect -- --test-threads=1
cargo test --manifest-path src-tauri/Cargo.toml --locked --lib chain::eth::submission -- --test-threads=1
cargo test --manifest-path src-tauri/Cargo.toml --locked --lib session::session_keeper -- --test-threads=1
```

Тест с локальным Anvil проверяет отправку штатного ETH-перевода, точное значение одобренного allowance и одноразовость подтверждения WalletConnect. В этом тесте программный обработчик заменяет системное окно и проверяет отказ пользователя, `personal_sign` и отзыв сессии до подписи. Отдельные тесты проверяют отключение до и после подписи. Для ручной проверки relay и нативного окна используется десктопное приложение, запущенное через `pnpm tauri dev`. [Интеграционные тесты](../walletconnect/tests.rs), [тесты отправки](../submission.rs)
