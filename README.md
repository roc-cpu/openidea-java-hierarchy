# Java Hierarchy

An [OpenIDEA](https://github.com/l0ng-ai/openidea) plugin for Java developers who work with service interfaces and their implementations. It adds gutter arrows between a parent method and the methods that override it, jumps from a call to the one method that matches the receiver's declared type, and puts a Spring bean icon on injected fields.

Open `TasksService.java` next to `TasksServiceImpl.java` in a project where the interface declares `TaskVO query(TaskQDTO q) throws Exception;` and the implementation overrides it. Once background indexing finishes, `query` in the interface has a down arrow that opens the implementation, and `query` in the implementation has an up arrow that opens the interface. `@Autowired private TasksService tasksService;` shows a bean icon that opens `TasksServiceImpl`.

## What you get

- **Up and down arrows.** A method that overrides or implements another one gets an up arrow to the parent declaration. The parent declaration gets a down arrow to every implementation, including indirect ones through an abstract base class. One target opens directly; several open a chooser.
- **Precise go-to-declaration at call sites.** When `user` in `user.save()` is a method parameter or an injected field, the call goes to `save` on the declared type of `user` instead of listing every method named `save`.
- **Spring bean icons.** `@Autowired`, `@Inject` and `@Resource` fields get an icon that opens the bean for the field's type: the annotated class itself, an annotated class that implements or extends it, or a `@Bean` method returning that type. When none exists, it opens the type declaration, as with a MyBatis mapper interface.
- **Completion.** While you type a method name after a dot, the matching methods of the receiver's type are offered first, labelled `精确`.

## How it works

The plugin reads the Java sources of the open project in a background index and publishes definitions, references and gutter markers to OpenIDEA. OpenIDEA resolves every click and jump from that index without calling plugin code while you type. Arrows appear once indexing finishes after a project is opened.

It needs one capability, `project.read`, to read those sources. It opens no network connection and starts no process.

## Limits

The plugin parses source text. It does not call a language server or infer types.

- Methods declared in inner and anonymous classes are not indexed, including the `Criteria` classes of MyBatis-generated `Example` classes.
- Lombok-generated methods do not exist in source, so calls to them have no target.
- A parent from `java.lang`, such as `Runnable`, is not resolved and gets no arrows.
- OpenIDEA keeps at most 200,000 index entries per project and stops indexing the remaining files, which then show no arrows. In one measurement, a project with 5,562 Java files produced 288,800 entries.
- When an implementation exists in the current module, the down arrow lists only implementations of that module. With many indirect implementations the list can be incomplete.
- Renaming an overriding method previews the parent method and its other implementations as well. Check the preview before applying.
- Call sites are matched by parameter count, so every overload with that count is listed. A parameter declared with a type variable, such as `set(T value)`, links to its override only when the subclass is not generic and names the type argument, as in `implements Base<String>`.

## Build and install

You need Rust with the `wasm32-wasip2` target and the `openidea-plugin` tool:

```sh
cargo install --locked --git https://github.com/l0ng-ai/openidea ide-host --bin openidea-plugin
```

Then build the plugin and load it as a linked folder:

```sh
cargo test
openidea-plugin build .
openidea-plugin link .
```

Reload plugins in OpenIDEA under Settings › Plugins. The plugin needs OpenIDEA API 1.3 or later and asks for `project.read`.

To package a release, sign it with your publisher key:

```sh
openidea-plugin pack . --key <publisher>.key --publisher <publisher>
```

## License

Apache-2.0. See [LICENSE](LICENSE).

[中文说明](README.zh-CN.md)
