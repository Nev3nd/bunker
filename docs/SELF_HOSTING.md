# Свой сервер

## Direct

`bunker-server` читает путь к конфигурации TOML из аргумента. Слушатель и сертификат задаются явно. Для v0.3.0 обновите и клиенты, и сигнализацию. Приглашение содержит версию сетевого адреса. Клиент принимает адрес `wss://host[:port]/v3/rooms`. Сертификат должен включать этот DNS или IP в SAN. Для локальной проверки используйте [команды README](../README.md).

Для Compose создайте `deploy/config/server.toml` из `deploy/config.example.toml` и поместите в тот же каталог `server.pem` с цепочкой сертификатов и `key.pem`. Предоставьте чтение ключа только доверенному оператору и UID/GID 65532 контейнера. Выполните `docker compose -f deploy/docker-compose.yml up --build` после выбора машины развёртывания. Compose публикует только TCP 7443 на loopback по умолчанию. `BUNKER_BIND_IP` и `BUNKER_HOST_PORT` управляют адресом и портом хоста.

На сигнализации нет медиа-портов. WebRTC-клиенты используют временные порты UDP и хост-кандидаты IPv4. Администратор настраивает firewall и доступность TCP для сигнализации. STUN можно указать на клиентах. В v0.3.0 сети, требующие TURN, могут остаться без голоса и видео. До внешнего развёртывания нужны тесты ACL/IPv4 NAT и контроль потока новых соединений на уровне прокси или firewall.

## Пример продакшн-развёртывания

Проверено 06.12.2026 на Debian 13 (nevend.ru) с сертификатом Let's Encrypt:

- Бинарник `bunker-server` из релизного архива лежит в `/opt/bunker/`, конфиг `/etc/bunker/server.toml` указывает `bind = "0.0.0.0:7443"` и копии сертификата в `/etc/bunker/tls/` (владелец root, группа сервисного пользователя `bunker`, режим 640).
- systemd-юнит `bunker-server.service` запускает процесс от непривилегированного пользователя с `NoNewPrivileges`, `ProtectSystem=strict`, `ProtectHome`, `PrivateTmp` и `Restart=on-failure`.
- Hook `/etc/letsencrypt/renewal-hooks/deploy/bunker.sh` копирует обновлённые сертификаты и перезапускает сервис после renew.
- Firewall (nftables) пропускает только TCP 7443 дополнительно к уже открытым портам; медиа идёт напрямую между клиентами.
- Проверка: `openssl s_client -connect host:7443 -servername host` и `bunker --video-probe wss://host:7443/v3/rooms /etc/ssl/certs/ca-certificates.crt`.

Клиенты указывают адрес `wss://host:7443/v3/rooms` в настройках сети; поле доверенного CA остаётся пустым для публичного сертификата. Для соединения через NAT укажите обоим клиентам STUN, например `stun:stun.l.google.com:19302`.

## TURN для симметричного NAT

Если проверки ICE не проходят (симметричный NAT или строгая фильтрация UDP), поднимите coturn на машине с публичным IP. Проверено 06.12.2026 на nevend.ru (Debian 13, `apt install coturn`):

- `/etc/turnserver.conf`: `listening-port=3478`, `tls-listening-port=5349`, `fingerprint`, `lt-cred-mech`, `user=bunker:<пароль>`, `realm=<домен>`, `cert`/`pkey` из Let's Encrypt, `no-cli`, `min-port=49152`, `max-port=65535`. Если публичный IP не на интерфейсе — добавьте `external-ip=<публичный>/<приватный>`.
- Сертификаты должны быть читаемы пользователем `turnserver` (группа с доступом к копиям сертификатов).
- Firewall: UDP 3478, TCP 5349 и UDP-диапазон relay-портов; `TURNSERVER_ENABLED=1` в `/etc/default/coturn`.
- Проверка: `turnutils_uclient -u bunker -w <пароль> -p 3478 -e <peer-ip> 127.0.0.1` (channel bind к loopback отклоняется штатно).
- Клиенты: в настройках сети `turn:host:3478`, пользователь и пароль TURN. Пароль — секрет владельца; передавайте участникам доверенным каналом. Соединение через relay помечается «Relayed».

## Server / LiveKit

Для будущего режима схема предусматривает отдельный LiveKit Server, без egress, ingress, транскодирования и записи. Axum ограничивает комнату шестью участниками и выдаёт подписанный короткий токен для конкретной комнаты. Запускать SFU следует с TLS для WSS, доступными ICE/UDP портами и TURN при необходимости. Официальная таблица перечисляет 7880/TCP для HTTP/WSS за TLS-прокси, 7881/TCP для ICE, настраиваемый диапазон 50000–60000/UDP или 7882/UDP для UDP mux, а также опциональные 3478/UDP и 5349/TCP для TURN. Выбор зависит от конфигурации и сети. Указанные 1–2 vCPU/1–2 ГБ остаются гипотезой для измерений. [Документация портов LiveKit](https://docs.livekit.io/transport/self-hosting/ports-firewall/)
