# Java Hierarchy

OpenIDEA 插件：Java 实现类和父类方法互相跳转，并按接收者类型精确跳到同名方法。面向使用服务接口和实现类的 Java 开发者。

同一个项目里打开 `TasksService.java` 和 `TasksServiceImpl.java`，接口里声明 `TaskVO query(TaskQDTO q) throws Exception;`，实现类重写它。后台索引完成后，接口里的 `query` 左侧有向下箭头，点击打开实现；实现类里的 `query` 左侧有向上箭头，点击回到接口。`@Autowired private TasksService tasksService;` 左侧有 Bean 图标，点击打开 `TasksServiceImpl`。

## 功能

- **上下箭头**：重写或实现了父类方法的方法左侧有向上箭头，跳到父类声明。父类声明左侧有向下箭头，跳到每一个实现，包括经过抽象基类的间接实现。只有一个目标时直接打开，有多个时弹出列表。
- **调用点精确跳转**：`user.save()` 里的 `user` 是方法参数或注入字段时，只跳到它声明类型上的 `save`，不列出所有同名方法。
- **Spring Bean 图标**：`@Autowired`、`@Inject`、`@Resource` 字段左侧有图标，点击跳到这个类型的 Bean：带注解的类本身，实现或继承它的带注解类，或返回该类型的 `@Bean` 方法。找不到 Bean 时跳到类型声明，比如 MyBatis 的 mapper 接口。
- **补全**：在点号后输入方法名时，接收者类型上匹配的方法排在最前面，名字以“精确”开头，排序前缀是 `!`。

## 工作方式

插件在后台建立索引时读取当前项目里的 Java 源码和 `extends` / `implements`，把跳转关系发布给 OpenIDEA。点击箭头和跳转都由 OpenIDEA 从索引里直接解析，编辑时不调用插件。打开项目后要等后台索引跑完，箭头才会出现。

插件只申请 `project.read`，用来读取这些源码。它不访问网络，也不启动进程。

## 限制

插件只解析源码文本，不调用语言服务，也不做类型推导。

- 内部类和匿名类里声明的方法不被索引，包括 MyBatis 生成的 `Example` 类里的 `Criteria`。
- Lombok 生成的方法在源码里不存在，调用它们时解析不到目标。
- 父类来自 `java.lang` 时（比如 `Runnable`）解析不到，没有箭头。
- OpenIDEA 为每个项目最多保存 200,000 条索引记录，超出的文件不再索引，这些文件里没有箭头。我们的一次测量里，一个 5,562 个 Java 文件的项目产生了 288,800 条记录。
- 同一模块里有实现时，向下箭头只列出本模块的实现；间接的实现很多时，列表可能不完整。
- 在重写方法上重命名时，预览会包含父类方法和同级的其他实现，应用前请检查。
- 调用点按参数个数匹配，参数个数相同的重载都会列出。父类用类型变量声明的参数，比如 `set(T value)`，只有在非泛型子类写明了父类的类型实参时，比如 `implements Base<String>`，才能关联到重写它的方法。

## 构建和安装

需要 Rust 的 `wasm32-wasip2` 目标和 `openidea-plugin` 工具：

```sh
cargo install --locked --git https://github.com/l0ng-ai/openidea ide-host --bin openidea-plugin
```

然后构建插件，并把目录链接到 OpenIDEA：

```sh
cargo test
openidea-plugin build .
openidea-plugin link .
```

在 OpenIDEA 的 Settings › Plugins 里 Reload。插件需要 API 1.3 及以上，并申请 `project.read`。

发布时用发布者密钥签名打包：

```sh
openidea-plugin pack . --key <publisher>.key --publisher <publisher>
```

## 许可证

Apache-2.0，见 [LICENSE](LICENSE)。

[English](README.md)
