//! ngx-conf：配置解析层。
//!
//! 对照 nginx `src/core/ngx_conf_file.c`、`ngx_conf_module.c`：
//! - 词法分析（`ngx_conf_read_token` 语义：token、注释、引号、`$` 变量）→ M1
//! - 语法结构：指令 + 参数 + 块（对照 `ngx_command_t` 注册表模式）→ M1 骨架
//! - `include` / 环境变量展开 → 后续按需
