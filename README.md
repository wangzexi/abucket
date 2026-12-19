# abucket

适合个人自托管且 AI 友好的文件树 S3 网关。

- 多个后端挂成一棵路径树。
- 浏览器访问是文件树界面。
- API 访问是 S3 path-style 协议。
- 配置也是树上的文件：`/api/config.yaml`。
- 权限模型只有用户、路径和动作。

```mermaid
flowchart LR
  Q["QuarkOpen"]
  G["GitHub Release"]
  U["URL prefix"]
  S["S3 storage"]
  C["/api/config.yaml"]

  Q --> T["abucket path tree"]
  G --> T
  U --> T
  S --> T
  C --> T

  T --> B["browser: file tree"]
  T --> A["API: S3 path-style"]
  A --> AI["AI / scripts"]
  AI --> C
```

## Docker

```bash
docker run --rm \
  -p 9000:9000 \
  -e ABUCKET_CONFIG='/data/config.yaml' \
  -v abucket-data:/data \
  ghcr.io/wangzexi/abucket:latest
```

## 配置

配置文件由 `ABUCKET_CONFIG` 指定；文件不存在时会生成默认 YAML 配置。运行中的
配置通过 `/api/config.yaml` 读取和更新，Quark token 刷新后也会写回同一个文件。

S3 挂载的 `access_key`、`secret_key`、`session_token` 和 GitHub Releases
挂载的 `token` 可以直接写值，也可以引用服务进程的环境变量：

```yaml
options:
  access_key: ${GARAGE_ACCESS_KEY}
  secret_key: ${GARAGE_SECRET_KEY}
```

仅完整值 `${VARIABLE}` 会被替换；要写入字面量 `${VARIABLE}` 可使用 `$${VARIABLE}`。
环境变量必须存在且非空，引用会保留在配置文件中。Quark token 会自动刷新并写回配置，
目前不支持环境变量引用。

Quark API 请求的总超时为 30 秒。对象下载单独使用 30 秒连接超时和 60 秒读停滞
超时，持续传输的文件不会因超过 30 秒而中断；两类请求沿用挂载中的同一代理配置。

```bash
curl -u '<id>:<secret>' \
  'http://127.0.0.1:9000/api/config.yaml' > config.yaml

curl -X PUT \
  -u '<id>:<secret>' \
  --data-binary @config.yaml \
  'http://127.0.0.1:9000/api/config.yaml'
```

```yaml
bucket: abucket
mounts:
  - type: system_config
    path: /api/config.yaml
  - type: s3
    path: /public
    options:
      endpoint: https://s3.example.com
      bucket: public
      access_key: 20i9WXV8Tx
      secret_key: lrV7zeNdkL
users:
  - access_key_id: admin
    secret_access_key: ${ABUCKET_ADMIN_SECRET}
  - access_key_id: public
    secret_access_key: ${ABUCKET_PUBLIC_SECRET}
rules:
  - user: admin
    paths: [/, /*]
    actions: [ListBucket, HeadObject, GetObject, PutObject, DeleteObject]
  - user: admin
    paths: [/api/config.yaml]
    actions: [GetObject, PutObject]
  - user: anonymous
    paths: [/]
    actions: [ListBucket]
  - user: public
    paths: [/, /public, /public/*]
    actions: [ListBucket, HeadObject, GetObject, PutObject]
cache:
  enabled: true
  ttl_seconds: 600
```

Web 和 S3 共用同一套用户凭证。Web 输入 Access Key ID 和 Secret Access Key，
普通 HTTP API 使用 Basic，S3 客户端使用请求头中的 SigV4 签名。远程访问请使用 HTTPS。
`anonymous` 表示未携带凭证的请求。带了错误凭证的请求会被拒绝。

配置读写需要规则明确列出配置挂载路径。上例里的 `admin` 是一个自定义 ID，
可以读取和保存配置。配置读取会保留环境变量引用，省略明文密钥。保存时省略现有用户
或挂载的密钥字段会保留原值。首次配置用户，或仅提供文件服务时，可以直接编辑本地 YAML。

旧单 Key、`key_hash` 和 `ABUCKET_ROOT_KEY` 已移除。使用旧配置的实例可先删除旧用户
及对应规则，再按需要添加新的 ID 和 Secret。挂载本身的配置可以沿用。

完整配置注释由代码生成：看 `src/config.rs` 的 `config_yaml_comments()` 和 `validate_config()`。Mount 配置看 `src/mounts/*.rs`。

## 致谢

- [OpenList](https://github.com/OpenListTeam/OpenList)

## 协议

MIT
