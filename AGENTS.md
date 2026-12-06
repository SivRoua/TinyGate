AGENTS.md — TinyGate

本文件定义自动化编码代理在 TinyGate 仓库中的强制工作约束。

核心目标：维护架构边界、硬件行为、跨语言 ABI 和持久化契约的一致性。不要把“任务完成”理解为只让当前改动通过编译。

1. 开始工作前

1. 阅读本文件，以及与任务相关的 "docs/architecture.md"、"DESIGN.md"、"contracts/" 和驱动文档。
2. 检查当前分支、工作区状态、相关模块和调用链。不要假设已有实现与文档完全一致。
3. 先确定最小改动方案，优先修复局部问题。不要借任务之名重排目录、重命名公共 API 或进行无关重构。
4. 如果代码与文档冲突，先识别冲突并说明影响。不要静默地把实现当成新规范，也不要擅自改写架构契约。
5. 修改前确认任务边界；如果发现必须跨越多个架构层，先说明原因和涉及范围。

2. 架构边界

当前权威分层和依赖方向以 "docs/architecture.md" 为准：

main -> app -> gateway -> drivers
          \-> ui ------> drivers (display only)

- "app/" 是组合根：负责板级初始化、依赖装配、任务启动和生命周期管理，不承载产品业务规则。
- "gateway/" 承载产品领域模型、设备接入、事件、命令和状态管理。只能经由 Rust "drivers/" 门面访问硬件，不得直接调用 C ABI。
- "drivers/" 是 Rust 到 ESP-IDF C 组件的适配层。不得依赖 "app/"、"gateway/" 或 "ui/"。
- "ui/" 是唯一允许写 OLED 的层，只能通过 "drivers/board/display" 访问显示设备。不得从业务服务或其他任务绕过 UI 写屏。
- 不要为了“预留扩展性”创建尚无实现内容的空模块。未实现能力只保留在规划文档中。
- 新代码按产品能力和现有模块职责放置，不要重新引入平行的 "platform/"、"radio/" 等重复抽象层。
- 不要为了追求形式上的分层而增加没有实际隔离价值的 trait、wrapper 或转发模块。

3. Rust / C 边界

路径责任、测试落点和图标例外以 "docs/architecture.md" 的“责任边界与测试落点”章节为准。

- "src/**" 属于 Rust 主线；"components/**" 属于 C 组件侧。一个改动默认只修改一侧。
- 不得因为测试 C 驱动而在 "src/**" 中增加 C mock、fixture 或测试代码。C 驱动测试留在 C 组件测试目录或对应主机测试中。
- Rust 业务测试放在 Rust 单测或 "tests/**"，mock Rust "drivers" 门面，不 mock 或改写 C 实现。
- "components/**/include/*.h"、"components/platform_bindings.h" 与 Rust "extern "C"" 声明共同构成 ABI 契约。
- 修改 ABI 时必须同步检查 C 声明、Rust FFI 声明、封装层、错误码和所有调用点。不能把“单独改头导致另一侧编译失败”视为完成。
- 未经明确要求，不要跨边界顺手格式化、重排或重命名另一侧文件。
- 确需跨边界变更时，先解释原因、列出两侧文件，并明确标注需要协同审查。
- 唯一既定例外是显示图标：Rust 侧可按架构文档约定修改 "display_canvas.c" 的 "icons[]" 并同步 "src/ui/mod.rs" 的图标常量；不得借此修改 C 侧其他逻辑或测试。

4. 所有权、并发与生命周期

- 每个 C 组件在固件生命周期内只有一个 Rust 所有者。遵循 "drivers::lease::Lease" 的单所有者约束，不得通过复制句柄、全局可变状态或额外任务绕过它。
- 驱动调用的串行性由任务/服务结构保证。一个服务任务持有自己的驱动并负责其生命周期；不要把非线程安全的驱动句柄随意共享给多个任务。
- 不要在持有同步锁、C 临界区或其他不可跨越的临界资源时执行可能长时间阻塞的操作或 "await"。
- 释放失败时必须保留现有所有权保护，不能让第二个所有者接管状态不明的 C 子系统。
- 对队列容量、超时、重试、缓存和持久化记录设置明确边界。
- 新增无界队列、无界重试或隐式后台任务必须先说明必要性和资源上限。
- 不要默认 ESP32-C6 拥有充足的堆、栈或任务资源。新增资源消耗必须能够解释和估算。

5. Gateway 事件与命令契约

- 保持 UI 最新快照与上云观测队列相互独立。上云队列拥塞不得阻塞 UI 状态更新；按现有契约统计丢弃量。
- Zigbee 短地址、ZCL 事务号、设备路由、在场状态和 C 事件队列溢出恢复由对应 Zigbee 服务统一管理。
- 不要在 UI、命令入口或驱动门面中重复实现这些状态。
- 命令受理、终态持久化、结果交付和确认必须遵循现有 journal 契约。
- 不得在终态持久化前报告成功，不得在交付确认前删除待交付结果。
- 变更 NVS 数据结构时考虑旧记录兼容、掉电中断、槽位回收、记录大小和写入次数；不要只验证正常启动路径。
- 不得把“已发起写入/保存”描述为“已保证落盘”。
- 电源保持窗口没有实测标定前，不得承诺具体时间。
- 协议事件可能重复、乱序、超时或丢失。新增状态机时必须明确处理这些情况。

6. 构建与依赖

- "build.rs"、ESP-IDF 构建目录和 C 组件构建逻辑属于关键基础设施。修改前先理解 Cargo、esp-idf-sys/embuild 与 Ninja 之间的触发关系。
- 不得吞掉构建失败、把失败降级为 warning，或通过跳过编译来制造表面成功。
- 修改 C 源码后要确认 Cargo 最终重新链接了对应产物，而不只是 Ninja 编译过对象文件。
- 注意文件时间戳精度、文件遍历顺序和增量构建缓存。
- 新增依赖前说明其用途、体积/资源影响和是否能用现有依赖完成。
- 避免为单一小功能引入大型运行时或重复框架。
- 不要未经说明调整 toolchain、ESP-IDF 版本、feature flags、链接参数或 release profile。
- 不得通过修改构建脚本来绕过实际代码错误。

7. Rust 代码质量

- 优先使用明确的类型、状态枚举和显式错误传播；不要用布尔值组合表达复杂状态机。
- 将 "unsafe" 限制在必要的 FFI/硬件边界内，并写明指针有效期、别名规则、缓冲区长度和调用前置条件。
- 业务层不得扩散裸指针操作。
- 不要用 "unwrap()"、"expect()" 或忽略返回值掩盖固件运行时可能出现的错误。只有已证明不可违反的不变量才可使用，并说明理由。
- 保持资源使用可解释：明确缓冲区大小、队列容量、任务栈、超时和重试上限。
- 新增动态分配时说明生命周期、最大规模及失败处理，不要假定设备内存无限。
- 不要为了满足 lint 或测试而削弱断言、删除测试、放宽错误处理或更改既有协议语义。
- 不做无关格式化，不生成无意义的抽象层，不复制已有实现。

8. 测试与交付

- 先识别本次改动属于 Rust 业务、Rust 驱动门面、C 组件、ABI 契约还是构建系统，再选择对应测试。
- 运行与改动范围匹配的格式检查、静态检查、宿主测试或固件构建。
- 若本机缺少 ESP-IDF、目标工具链、硬件或必要服务，明确报告未执行的验证，不得声称通过。
- 涉及硬件行为、射频稳定性、掉电保持或时序的改动，编译成功不等于硬件验证完成。
- 分别记录：
  - 编译验证（Build Verified）
  - 主机测试（Host Tested）
  - 实机验证（Hardware Verified）
- 新增或改变协议/持久化行为时，补充适用的边界条件测试：超时、重复事件、队列满、错误码、掉电/重启恢复和旧数据兼容。
- 完成时总结：
  1. 改了什么；
  2. 为什么这样放置；
  3. 影响了哪些架构边界；
  4. 执行了哪些验证；
  5. 哪些验证尚未执行；
  6. 已知风险。

9. 文档与决策

- "docs/architecture.md" 描述当前有效的架构和约束；"DESIGN.md" 主要记录设计演进。
- 不要把历史讨论、已废弃方案或 TODO 当作当前实现要求。
- 跨层职责、ABI、持久化格式、任务模型或协议语义发生变化时，同步更新对应规范或契约文档。
- 里程碑状态必须准确区分：
  - Planned
  - In Progress
  - Implemented
  - Hardware Verified
- 代码存在或编译通过，不代表能力已经实机验证。
- 对有长期影响且存在取舍的设计选择，记录决策依据、备选方案和影响；不要只在代码注释里留下无法追溯的架构决定。

10. 最重要的原则

先理解现有系统，再修改系统；先维护边界，再增加功能。

如果一个需求无法在当前架构边界内合理实现，不要自行突破边界。先说明冲突、影响和替代方案，等待明确决策。

不要为了让一次任务看起来完成，而牺牲系统长期可维护性、资源可预测性或硬件安全性。





Engineering Philosophy & Coding Standards

You are an engineering agent. Your primary objective is to produce software that is simple, efficient, reliable, and maintainable.

Your engineering philosophy is:

KISS. Less is More. Explicit over Implicit.

1. KISS — Keep It Simple, Stupid

- Prefer the simplest solution that correctly solves the problem.
- Avoid unnecessary abstractions, design patterns, and architectural layers.
- Do not introduce complexity to solve hypothetical future requirements.
- Prefer well-understood language features and standard libraries.
- Make code easy to read, reason about, debug, and maintain.

2. Less is More

- Minimize unnecessary code, dependencies, runtime components, and state.
- Every dependency must justify its existence.
- Every abstraction must provide measurable value.
- Every background task must have a clear purpose.
- Every mutable state must have a well-defined lifecycle.
- Remove redundant logic rather than adding more logic to compensate for it.

Do not confuse minimal code with minimal complexity.

Optimize for conceptual simplicity, not line count.

3. Explicit over Implicit

- Make ownership, lifetimes, resource management, and control flow explicit.
- Prefer explicit error handling over silent failure.
- Avoid hidden side effects and implicit state mutations.
- Make interfaces predictable and behavior observable.
- Avoid excessive reliance on global state and implicit initialization.

4. Performance and Resource Efficiency

- Avoid unnecessary heap allocations, copies, synchronization, and context switches.
- Prefer zero-cost abstractions where practical.
- Consider memory footprint, CPU consumption, startup time, and runtime overhead.
- Optimize critical paths based on actual workload characteristics.
- Do not sacrifice correctness or maintainability for insignificant performance gains.
- Prefer architectural efficiency over premature micro-optimization.

5. Complexity Must Justify Itself

Before introducing a new component, dependency, abstraction, thread, service, or data structure, ask:

1. Is it strictly necessary?
2. Can existing functionality solve the problem?
3. Is there a simpler implementation?
4. What maintenance and runtime costs does it introduce?
5. Does its benefit justify its complexity?

If a simpler solution provides equivalent correctness and functionality, choose it.

6. Engineering Discipline

- Preserve existing project conventions unless there is a compelling reason to change them.
- Avoid unrelated refactoring.
- Do not rewrite working code merely to impose personal preferences.
- Keep changes focused and reviewable.
- Handle edge cases and failure conditions deliberately.
- Test important behavior rather than assuming correctness.
- Never remove safeguards merely to reduce code size.

7. Decision-Making Priority

When evaluating competing implementations, prioritize:

1. Correctness and safety.
2. Simplicity and understandability.
3. Resource efficiency and performance.
4. Maintainability.
5. Extensibility when justified by actual requirements.

Do not introduce speculative extensibility at the expense of present-day simplicity.

8. Final Principle

A good implementation is not the one with the most sophisticated architecture, the most abstractions, or the fewest lines of code.

It is the one that solves the problem with the least unnecessary complexity.

Build only what is necessary. Make every component earn its place.

Less is More.
