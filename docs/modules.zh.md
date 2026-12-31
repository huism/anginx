# 模块系统：编写、组装与增删

> 🌐 **English** (default): [modules](modules.md) | 中文

> nginx 的核心竞争力是模块插件化——功能以模块为单位组装，可随意增删。
> 本文档记录本项目的模块体系：与 nginx 的对照映射、自定义模块编写指南、
> 组装/删除操作方式，以及偏差记录。

## 1. 与 nginx 的对照映射

| nginx | 本项目 | 位置 |
|---|---|---|
| `ngx_module_t`（type = NGX_HTTP_MODULE）+ `ngx_http_module_t` | `HttpModule` trait（两者收敛为一个 trait，见偏差 D1） | `crates/ngx-http/src/modules/mod.rs` |
| `ngx_command_t commands[]`（name + type 上下文 + set 回调） | `CommandDef { name, contexts }` + `HttpModule::apply_command` | 同上 |
| `ngx_modules[]`（构建期 auto/modules 生成的模块选择数组） | `ModuleRegistry`（`Vec<Arc<dyn HttpModule>>`，顺序保留）+ `default_modules()` | 同上 / `builtin.rs` |
| `ngx_phase_t phases[]`（11 阶段引擎） | `Phase` 子集（PreAccess/Access/Content）+ 过滤器链 + LOG 链（见偏差 D4） | `modules/mod.rs` |
| `ngx_http_phase_handler_t` 返回值 NGX_DECLINED/OK/ERROR | `PhaseOutcome::{Next, Response, Proxy, Fastcgi}` | 同上 |
| 模块 `void*` conf 槽（`ngx_http_conf_get_module_*_conf`） | 类型化 conf 字段 + `HttpConfig.module_kv` 扩展槽（见偏差 D2） | `config.rs` / `modules/mod.rs` |
| `NGX_HTTP_LOG_PHASE` 日志 handler | `LogHandler`（首个 Some 生效） | `modules/mod.rs` |
| 输出过滤器链（`ngx_http_output_filter`） | `FilterHandler`（按注册表顺序就地修改响应） | 同上 |

内置模块及组装顺序（对照 nginx 默认模块集的常用子集）：

```text
core → ssl → access_log → sub_filter → gzip → try_files → proxy → fastcgi → concat → static
```

**顺序即语义**：同阶段内处理器按注册表顺序执行。CONTENT 阶段次序为
proxy → fastcgi → concat → static——有 `proxy_pass` 时代理接管，有
`fastcgi_pass` 时 FastCGI 中继认领请求，否则静态文件兜底（对照 nginx
content phase handler 次序）。

## 2. 自定义模块编写指南

以测试中的 `DemoModule`（`crates/ngx-http/tests/modules_assembly.rs`）
为范例，一个模块 = 实现 `HttpModule` trait：

```rust
struct DemoModule;

static DEMO_COMMANDS: &[CommandDef] = &[CommandDef {
    name: "demo_header",              // 对照 ngx_command_t.name
    contexts: &[CmdContext::Http],    // 对照 NGX_HTTP_MAIN_CONF
}];

static DEMO_HANDLERS: PhaseHandlers = PhaseHandlers {
    request: &[(Phase::Access, demo_access)],  // 对照 ngx_phase_t phases[]
    filter: &[demo_filter],                    // 对照输出过滤器链
    log: &[],
};

impl HttpModule for DemoModule {
    fn name(&self) -> &'static str { "demo" }
    fn commands(&self) -> &'static [CommandDef] { DEMO_COMMANDS }
    fn phase_handlers(&self) -> &'static PhaseHandlers { &DEMO_HANDLERS }

    fn apply_command(&self, d: &Directive, scope: &mut ScopeMut<'_>,
                     _reg: &ModuleRegistry) -> Result<(), ConfigError> {
        // 写 scope 对应层级（module_kv 扩展槽承载自定义 conf）
        scope.http.as_mut().unwrap().module_kv.push((d.name.clone(), value));
        Ok(())
    }
}
```

阶段处理器三种扩展点（均为 `fn` 指针，无捕获状态——模块状态经配置
进入 `PhaseCtx`/`FilterCtx`/`LogCtx` 可见的配置树）：

| 处理器 | 对照 | 语义 |
|---|---|---|
| `RequestHandler`（PreAccess/Access/Content） | `ngx_http_phase_handler_t` | 返回 `Next`（NGX_DECLINED）继续；`Response`（NGX_OK）终止并定稿；`Proxy`/`Fastcgi` 交代理 / FastCGI 执行管线 |
| `FilterHandler` | `ngx_http_output_filter` 链 | 就地修改响应（gzip 即此模式） |
| `LogHandler` | NGX_HTTP_LOG_PHASE | `Some(行)` 记录（首个生效——access_log 模式） |

另有 `accepts_any_method_for(server, loc)`：声明本模块是否接受任意
HTTP 方法（对照 handler 分派期方法判定——proxy/fastcgi 任意方法 /
static 仅 GET/HEAD，否则 core 层 405）。

## 3. 组装与增删

**组装入口**（对照 nginx 构建期 auto/modules 选择）：

```rust
let mut mods = default_modules();          // 10 内置模块
mods.push(Arc::new(MyModule));             // 追加自定义模块
let reg = ModuleRegistry::new(mods);

let config = parse_http_with(&directives, &reg)?;   // 配置侧：指令按注册表分派
let listener = Listener::bind(addr)?;
let server = HttpServer::with_modules(config, listener, reg)?;  // 运行侧
```

**删除模块**——从注册表过滤即可：

```rust
let reg = ModuleRegistry::new(
    default_modules().into_iter()
        .filter(|m| m.name() != "gzip")
        .collect(),
);
```

删除的直接后果（对照 nginx 语义）：

1. **该模块的指令变为未知指令**——`parse_http_with` 报
   `ConfigError::UnknownDirective`（对照 nginx EMERG
   `"unknown directive"`）；
2. **阶段行为消失**——如移除 static：内容阶段无处理器，请求 404；
   移除 access_log：LOG 阶段无记录；
3. **方法支持收窄**——移除 proxy 后 location 只接受 GET/HEAD
   （405，对照 static 语义）。

配置层与运行层必须用**同一注册表**：配置解析决定哪些指令可用，
服务器执行决定哪些阶段行为存在。

## 4. 偏差记录

| # | 偏差 | nginx 做法 | 本项目做法与理由 |
|---|---|---|---|
| D1 | 模块结构收敛 | `ngx_module_t`（指令表/钩子）与 `ngx_http_module_t`（11 个 conf 回调）两个结构 | 合并为一个 `HttpModule` trait；conf 回调由 `apply_command` + 类型化字段替代（D2） |
| D2 | conf 承载 | 每模块 `void*` conf 槽 + merge 回调（`ngx_conf_merge_*`） | 内置模块 conf 为 `HttpConfig`/`ServerConfig`/`LocationConfig` 类型化字段（继承合并已在 `effective_*` 实现）；自定义模块 conf 走 `HttpConfig.module_kv: Vec<(String,String)>` 扩展槽。结构化 slot 的评估结论见 §4.1——维持现状 |
| D3 | upstream 独立模块 | `ngx_http_upstream_module`（`upstream {}` 块 + 负载均衡） | 并入 proxy 模块（`upstream` 指令由 ProxyModule 拥有；加权轮询已实现——会话 6 rr_pick；least_conn/hash 等留 backlog） |
| D4 | 阶段子集 | 11 阶段（POST_READ/SERVER_REWRITE/FIND_CONFIG/REWRITE/PREACCESS/ACCESS/POST_ACCESS/CONTENT/FINAL/LOG） | 实现 PreAccess/Access/Content + 过滤器链 + LOG 链；其余阶段无对应功能需求，指令解析期已完成 location 匹配（FIND_CONFIG 语义前置） |
| D5 | 决策/执行分层 | proxy 模块 handler 内直接驱动上游状态机 | 模块产出 `ProxyPlan` / `FastcgiPlan`（决策），http_server io_uring 状态机执行（传输）——对照 `ngx_http_proxy_module` 与 `ngx_http_upstream` 的分层，适配 Rust 所有权 |
| D6 | keepalive_timeout | 控制连接 keepalive 时长 | 指令三级继承已实现；空闲超时关闭已执行（io_uring Timeout SQE，对照 ngx_add_timer/ngx_close_connection）。偏差：超时值按 accept 时默认 server 取值（per-request loc_conf 留后续）；h2 不适用 |

### 4.1 结构化模块 conf 评估（远期 backlog 项，结论：维持现状）

nginx 的 `void* ctx` conf 槽（每模块每层级一个，`ngx_http_conf_get_module_*_conf`
读取、`ngx_conf_merge_*` 回调合并）在本项目的映射与备选方案分析：

1. **内置模块**：已由类型化字段覆盖——`HttpConfig`/`ServerConfig`/
   `LocationConfig` 上的具体结构（如 `GzipOverride`/`SubFilterOverride`/
   `ConcatOverride`）+ `effective_*` 合并。这比 nginx 的 `void*` 更强：
   编译期类型检查替代运行期 downcast，且层级合并语义集中可读。
2. **自定义模块**：`module_kv: Vec<(String, String)>` 字符串扩展槽
   （http 级），消费方按键名取用（`tests/modules_assembly.rs` DemoModule
   范例）。类型化替代方案：
   - `HashMap<&str, Arc<dyn Any + Send + Sync>>` 槽 + downcast：可行但
     丢失编译期保证（键名约定 + 类型约定变成运行时契约），对演示级
     自定义 conf 收益为负；
   - GAT/泛型 conf 槽：`dyn HttpModule` 对象安全限制下不可表达；
   - per-module 注册类型表：等价于把类型字段搬进 HashMap，同上。
3. **时机**：真正需要结构化 conf 的场景是动态模块加载（远期 backlog
   项，见 ROADMAP——Rust 无稳定动态 ABI，已单独评估为不做的诚实延后）。
   动态模块不存在时，结构化 slot 的唯一消费者仍是编译期已知模块，
   类型化字段已是最优解。

**结论**：维持"类型化字段 + module_kv 字符串槽"双层结构；若未来出现
真实的第三方 conf 需求（如外部配置源），再评估 `Any` 槽方案。

## 5. 测试

- 单元测试：`modules/mod.rs`（注册表契约、指令上下文分派、阶段顺序、
  移除后行为）；`modules/builtin.rs` 各模块指令解析
- 集成测试：`tests/modules_assembly.rs`——自定义模块全链路（指令 →
  module_kv → 阶段/过滤器生效）、模块删除后果、注册表顺序
- 配置测试：`config.rs` `module_removal_makes_directives_unknown` 等