// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! The image class library: small Java substitutes for the `java.base`
//! classes an image needs before `java.base` itself is in the closed world,
//! today the `Throwable` hierarchy the compiler and runtime raise and
//! `System` (`arraycopy`; `out` and `err` are modeled by the compiler).
//!
//! Sources are `aot/classlib/**/*.java`; the checked-in class files are
//! rebuilt, from `aot/classlib`, with
//! `javac -g -nowarn --add-modules java.management --add-reads java.base=java.management --patch-module java.base=.:../classlib-stubs -d . java/io/*.java java/net/*.java java/nio/charset/*.java sun/nio/ch/*.java java/lang/*.java java/lang/invoke/*.java java/lang/ref/*.java java/lang/reflect/*.java java/math/*.java java/security/*.java java/util/*.java java/util/regex/*.java java/util/stream/*.java java/util/zip/*.java java/util/concurrent/*.java javax/crypto/*.java jdk/internal/misc/*.java jdk/internal/reflect/*.java jdk/internal/util/*.java jdk/internal/vm/*.java org/graalvm/nativeimage/*.java sun/nio/cs/*.java sun/nio/fs/*.java sun/security/util/*.java`
//! (`;` for `:` on Windows), then `rm -r jdk/internal/access java/math/BigInteger.class java/util/concurrent/StructuredTaskScopeImpl.class sun/nio/fs/Unix*.class java/lang/ThreadGroup.class`: the stubs
//! under `aot/classlib-stubs` only let javac accept partial implementations
//! of JDK interfaces and are never shipped.
//! They are looked up before the user classpath, as the boot loader is, and
//! their frames never appear in stack traces. Methods named `cvm*` are the
//! entry points the compiler calls (exception factories, the uncaught
//! handler) and the natives the substrate links.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

macro_rules! substitutes {
    ($($name:literal),* $(,)?) => {
        &[$((
            $name,
            include_bytes!(concat!("../classlib/", $name, ".class")) as &[u8],
        )),*]
    };
}

/// `(internal name, class file)` of every substitute.
pub const CLASSES: &[(&str, &[u8])] = substitutes![
    "java/io/CvmIO",
    "java/io/CvmStd",
    "java/io/CvmStd$In",
    "java/io/PrintStream",
    "java/net/CvmInterfaces",
    "java/net/CvmResource",
    "java/net/CvmResource$1",
    "java/net/CvmResource$Named",
    "java/net/CvmInet",
    "jdk/internal/misc/CvmSys",
    "sun/nio/ch/CvmNet",
    "sun/nio/ch/CvmNet$Waits",
    "java/lang/ArithmeticException",
    "java/lang/ArrayIndexOutOfBoundsException",
    "java/lang/ArrayStoreException",
    "java/lang/Class",
    "java/lang/ClassLoader",
    "java/lang/ClassValue",
    "java/lang/ClassCastException",
    "java/lang/CvmArrayTypes",
    "java/lang/CvmEnv",
    "java/lang/CvmFormat",
    "java/lang/CvmGroup",
    "java/lang/CvmLoaderValues",
    "java/lang/CvmLogger",
    "java/lang/CvmManagement",
    "java/lang/CvmSignals",
    "java/lang/OutOfMemoryError",
    "java/lang/CvmJavaLangAccess",
    "java/lang/CvmSpecialCasing",
    "java/lang/CvmStackWalker",
    "java/lang/CvmStackWalker$Frame",
    "java/lang/CvmStringCoding",
    "java/lang/CvmLoader",
    "java/lang/CvmModule",
    "java/lang/CvmThreadLocal",
    "java/lang/CvmThreadBuilder",
    "java/lang/CvmThreadBuilder$Platform",
    "java/lang/CvmThreadBuilder$Virtual",
    "java/lang/Error",
    "java/lang/Exception",
    "java/lang/ExceptionInInitializerError",
    "java/lang/IllegalArgumentException",
    "java/lang/Integer$IntegerCache",
    "java/lang/IllegalStateException",
    "java/lang/IndexOutOfBoundsException",
    "java/lang/LinkageError",
    "java/lang/NegativeArraySizeException",
    "java/lang/NoClassDefFoundError",
    "java/lang/NullPointerException",
    "java/lang/Object",
    "java/lang/RuntimeException",
    "java/lang/StackOverflowError",
    "java/lang/System",
    "java/lang/System$Logger",
    "java/lang/System$Logger$Level",
    "java/lang/Thread",
    "java/lang/Thread$Builder",
    "java/lang/Thread$Builder$OfPlatform",
    "java/lang/Thread$Builder$OfVirtual",
    "java/lang/Thread$State",
    "java/lang/Thread$UncaughtExceptionHandler",
    "java/lang/Throwable",
    "java/lang/UnsupportedOperationException",
    "java/lang/VirtualMachineError",
    "java/lang/invoke/CvmHandles",
    "java/lang/invoke/CvmHandles$Body",
    "java/lang/invoke/CvmHandles$Of",
    "java/lang/invoke/CvmHandles$Varargs",
    "java/lang/invoke/CvmHandles$Adapter",
    "java/lang/invoke/CvmHandles$Constant",
    "java/lang/invoke/CvmHandles$Direct",
    "java/lang/invoke/CvmHandles$Dropped",
    "java/lang/invoke/CvmHandles$FilteredArguments",
    "java/lang/invoke/CvmHandles$FilteredReturn",
    "java/lang/invoke/CvmHandles$Guard",
    "java/lang/invoke/CvmHandles$Inserted",
    "java/lang/invoke/CvmVarHandles",
    "java/lang/invoke/CvmVarHandles$Bytes",
    "java/lang/invoke/CvmVarHandles$Elements",
    "java/lang/invoke/CvmVarHandles$Field",
    "java/lang/invoke/MethodHandle",
    "java/lang/invoke/MethodHandles",
    "java/lang/invoke/MethodHandles$Lookup",
    "java/lang/invoke/MethodType",
    "java/lang/invoke/VarHandle",
    "java/lang/invoke/VarHandle$AccessMode",
    "java/lang/ref/CvmReference",
    "java/lang/reflect/AccessibleObject",
    "java/lang/reflect/Constructor",
    "java/lang/reflect/CvmAnnotatedType",
    "java/lang/reflect/CvmArray",
    "java/lang/reflect/Executable",
    "java/lang/reflect/Field",
    "java/lang/reflect/Method",
    "java/lang/reflect/Proxy",
    "java/lang/reflect/RecordComponent",
    "java/math/CvmBigInteger",
    "java/nio/charset/IllegalCharsetNameException",
    "java/security/CvmSecureRandom",
    "java/util/CvmBundles",
    "java/util/CvmCollectionAccess",
    "java/util/CvmFormat",
    "java/util/CvmHashMap",
    "java/util/CvmTripwire",
    "java/util/ServiceLoader",
    "java/util/ServiceLoader$1",
    "java/util/ServiceLoader$2",
    "java/util/ServiceLoader$Provider",
    "java/util/concurrent/CvmForkJoin",
    "java/util/concurrent/CvmRandomAccess",
    "java/util/concurrent/CvmStructured",
    "java/util/concurrent/CvmStructured$Timer",
    "java/util/concurrent/CvmThreadPerTaskExecutor",
    "java/util/regex/CvmPattern",
    "java/util/stream/CvmNodes",
    "java/util/stream/CvmStreams",
    "java/util/zip/CvmAdler",
    "java/util/zip/CvmZip",
    "javax/crypto/CvmCrypto",
    "jdk/internal/misc/CDS",
    "jdk/internal/misc/CvmVM",
    "jdk/internal/misc/InnocuousThread",
    "jdk/internal/misc/Unsafe",
    "jdk/internal/misc/UnsafeConstants",
    "jdk/internal/reflect/CvmAnnotations",
    "jdk/internal/reflect/CvmCaller",
    "jdk/internal/reflect/CvmGenerics",
    "jdk/internal/reflect/CvmReflect",
    "jdk/internal/reflect/CvmReflect$Entry",
    "jdk/internal/reflect/CvmSwitch",
    "jdk/internal/util/CvmPreconditions",
    "jdk/internal/vm/ContinuationSupport",
    "jdk/internal/vm/SharedThreadContainer",
    "jdk/internal/vm/ThreadContainers",
    "jdk/internal/vm/ThreadContainers$Root",
    "jdk/internal/util/ReferencedKeyMap",
    "jdk/internal/util/ReferencedKeySet",
    "jdk/internal/util/StaticProperty",
    "org/graalvm/nativeimage/ImageInfo",
    "sun/nio/cs/CvmCharsets",
    "sun/nio/fs/CvmFs",
    "sun/security/util/CvmSecurityProperties",
];

/// `java.base` methods whose calls go to a class-library method of the
/// same name: `(class, name, descriptor, substitute)`. A static method's
/// substitute has the same descriptor; an instance method's is static and
/// takes the receiver, as an `Object`, as its first parameter.
pub const METHODS: &[(&str, &str, &str, &str)] = &[
    (
        "java/net/URL$DefaultFactory",
        "createURLStreamHandler",
        "(Ljava/lang/String;)Ljava/net/URLStreamHandler;",
        "java/net/CvmResource",
    ),
    (
        "javax/crypto/JceSecurity",
        "getVerificationResult",
        "(Ljava/security/Provider;)Ljava/lang/Exception;",
        "javax/crypto/CvmCrypto",
    ),
    (
        "javax/crypto/JceSecurity",
        "setupJurisdictionPolicies",
        "()V",
        "javax/crypto/CvmCrypto",
    ),
    (
        "java/util/Formatter",
        "getZero",
        "(Ljava/util/Locale;)C",
        "java/util/CvmFormat",
    ),
    (
        "java/util/Formatter$FormatSpecifier",
        "localizedMagnitude",
        "(Ljava/util/Formatter;Ljava/lang/StringBuilder;Ljava/lang/CharSequence;IIILjava/util/Locale;)Ljava/lang/StringBuilder;",
        "java/util/CvmFormat",
    ),
    (
        "java/lang/management/ManagementFactory",
        "platformComponents",
        "()Ljava/util/Collection;",
        "java/util/CvmFormat",
    ),
    (
        "jdk/internal/loader/BootLoader",
        "getUnnamedModule",
        "()Ljava/lang/Module;",
        "java/lang/CvmModule",
    ),
    (
        "sun/misc/Unsafe",
        "beforeMemoryAccess",
        "()V",
        "jdk/internal/misc/CvmVM",
    ),
    (
        "java/util/ResourceBundle",
        "getBundleImpl",
        "(Ljava/lang/Module;Ljava/lang/Module;Ljava/lang/String;Ljava/util/Locale;Ljava/util/ResourceBundle$Control;)Ljava/util/ResourceBundle;",
        "java/util/CvmBundles",
    ),
    (
        "java/util/logging/LogRecord$CallerFinder",
        "get",
        "()Ljava/util/Optional;",
        "java/util/CvmFormat",
    ),
    (
        "jdk/internal/loader/ClassLoaders",
        "appClassLoader",
        "()Ljava/lang/ClassLoader;",
        "java/lang/CvmLoader",
    ),
    (
        "jdk/internal/loader/ClassLoaders",
        "platformClassLoader",
        "()Ljava/lang/ClassLoader;",
        "java/lang/CvmLoader",
    ),
    (
        "sun/net/InetAddressCachePolicy",
        "getProperty",
        "(Ljava/lang/String;Ljava/lang/String;)Ljava/lang/Integer;",
        "java/net/CvmInet",
    ),
    (
        "java/security/Security$SecPropLoader",
        "loadExtra",
        "()V",
        "java/security/CvmSecureRandom",
    ),
    (
        "jdk/internal/loader/BootLoader",
        "loadLibrary",
        "(Ljava/lang/String;)V",
        "java/lang/System",
    ),
    (
        "sun/nio/cs/StandardCharsets",
        "lookup",
        "(Ljava/lang/String;)Ljava/nio/charset/Charset;",
        "sun/nio/cs/CvmCharsets",
    ),
    (
        "java/lang/String",
        "format",
        "(Ljava/lang/String;[Ljava/lang/Object;)Ljava/lang/String;",
        "java/lang/CvmFormat",
    ),
    (
        "jdk/internal/util/Preconditions",
        "outOfBounds",
        "(Ljava/util/function/BiFunction;Ljava/lang/String;[Ljava/lang/Number;)Ljava/lang/RuntimeException;",
        "jdk/internal/util/CvmPreconditions",
    ),
    (
        "java/lang/StackWalker",
        "walk",
        "(Ljava/util/function/Function;)Ljava/lang/Object;",
        "java/lang/CvmStackWalker",
    ),
    (
        "java/lang/StackWalker",
        "forEach",
        "(Ljava/util/function/Consumer;)V",
        "java/lang/CvmStackWalker",
    ),
    (
        "java/lang/StackWalker",
        "getCallerClass",
        "()Ljava/lang/Class;",
        "java/lang/CvmStackWalker",
    ),
    (
        "jdk/internal/logger/DefaultLoggerFinder",
        "isSystem",
        "(Ljava/lang/Module;)Z",
        "java/lang/CvmLogger",
    ),
    (
        "java/lang/String",
        "decodeWithDecoder",
        "(Ljava/nio/charset/CharsetDecoder;[C[BII)I",
        "java/lang/CvmStringCoding",
    ),
    (
        "java/lang/String",
        "encodeWithEncoder",
        "(Ljava/nio/charset/Charset;B[BZ)[B",
        "java/lang/CvmStringCoding",
    ),
    (
        "java/lang/ConditionalSpecialCasing",
        "isFinalCased",
        "(Ljava/lang/String;ILjava/util/Locale;)Z",
        "java/lang/CvmSpecialCasing",
    ),
    (
        "sun/text/Normalizer",
        "getCombiningClass",
        "(I)I",
        "java/lang/CvmSpecialCasing",
    ),
    (
        "java/lang/ThreadLocal",
        "printStackTrace",
        "()V",
        "java/lang/CvmThreadLocal",
    ),
    (
        "java/util/regex/Pattern",
        "N",
        "()I",
        "java/util/regex/CvmPattern",
    ),
    (
        "java/util/regex/Pattern$NFCCharProperty",
        "match",
        "(Ljava/util/regex/Matcher;ILjava/lang/CharSequence;)Z",
        "java/util/regex/CvmPattern",
    ),
    (
        "java/util/regex/Pattern",
        "normalize",
        "(Ljava/lang/String;)Ljava/lang/String;",
        "java/util/regex/CvmPattern",
    ),
    (
        "jdk/internal/access/SharedSecrets",
        "getJavaUtilCollectionAccess",
        "()Ljdk/internal/access/JavaUtilCollectionAccess;",
        "java/util/CvmCollectionAccess",
    ),
    (
        "java/util/Tripwire",
        "trip",
        "(Ljava/lang/Class;Ljava/lang/String;)V",
        "java/util/CvmTripwire",
    ),
    (
        "java/util/stream/Tripwire",
        "trip",
        "(Ljava/lang/Class;Ljava/lang/String;)V",
        "java/util/stream/CvmStreams",
    ),
    (
        "java/util/stream/Nodes",
        "flatten",
        "(Ljava/util/stream/Node;Ljava/util/function/IntFunction;)Ljava/util/stream/Node;",
        "java/util/stream/CvmNodes",
    ),
    (
        "java/util/stream/Nodes",
        "flattenInt",
        "(Ljava/util/stream/Node$OfInt;)Ljava/util/stream/Node$OfInt;",
        "java/util/stream/CvmNodes",
    ),
    (
        "java/util/stream/Nodes",
        "flattenLong",
        "(Ljava/util/stream/Node$OfLong;)Ljava/util/stream/Node$OfLong;",
        "java/util/stream/CvmNodes",
    ),
    (
        "java/util/stream/Nodes",
        "flattenDouble",
        "(Ljava/util/stream/Node$OfDouble;)Ljava/util/stream/Node$OfDouble;",
        "java/util/stream/CvmNodes",
    ),
    (
        "java/util/stream/AbstractPipeline",
        "isParallel",
        "()Z",
        "java/util/stream/CvmStreams",
    ),
    (
        "java/math/BigInteger",
        "multiplyToomCook3",
        "(Ljava/math/BigInteger;Ljava/math/BigInteger;ZI)Ljava/math/BigInteger;",
        "java/math/CvmBigInteger",
    ),
    (
        "java/math/BigInteger",
        "squareToomCook3",
        "(ZI)Ljava/math/BigInteger;",
        "java/math/CvmBigInteger",
    ),
    (
        "java/security/SecureRandom",
        "getSeed",
        "(I)[B",
        "java/security/CvmSecureRandom",
    ),
    (
        "sun/security/util/SecurityProperties",
        "includedInExceptions",
        "(Ljava/lang/String;)Z",
        "sun/security/util/CvmSecurityProperties",
    ),
    (
        "java/util/concurrent/ConcurrentHashMap",
        "comparableClassFor",
        "(Ljava/lang/Object;)Ljava/lang/Class;",
        "java/util/CvmHashMap",
    ),
    (
        "java/util/HashMap",
        "comparableClassFor",
        "(Ljava/lang/Object;)Ljava/lang/Class;",
        "java/util/CvmHashMap",
    ),
    (
        "java/lang/reflect/Array",
        "newInstance",
        "(Ljava/lang/Class;I)Ljava/lang/Object;",
        "java/lang/reflect/CvmArray",
    ),
    (
        "java/util/concurrent/ForkJoinPool",
        "managedBlock",
        "(Ljava/util/concurrent/ForkJoinPool$ManagedBlocker;)V",
        "java/util/concurrent/CvmForkJoin",
    ),
    (
        "java/util/concurrent/Executors",
        "newVirtualThreadPerTaskExecutor",
        "()Ljava/util/concurrent/ExecutorService;",
        "java/util/concurrent/CvmThreadPerTaskExecutor",
    ),
    (
        "java/util/concurrent/Executors",
        "newThreadPerTaskExecutor",
        "(Ljava/util/concurrent/ThreadFactory;)Ljava/util/concurrent/ExecutorService;",
        "java/util/concurrent/CvmThreadPerTaskExecutor",
    ),
    (
        "java/util/concurrent/StructuredTaskScopeImpl",
        "scheduleTimeout",
        "(Ljava/time/Duration;)V",
        "java/util/concurrent/CvmStructured",
    ),
    (
        "jdk/internal/access/SharedSecrets",
        "getJavaUtilConcurrentTLRAccess",
        "()Ljdk/internal/access/JavaUtilConcurrentTLRAccess;",
        "java/util/concurrent/CvmRandomAccess",
    ),
    (
        "jdk/internal/access/SharedSecrets",
        "getJavaLangAccess",
        "()Ljdk/internal/access/JavaLangAccess;",
        "java/lang/CvmJavaLangAccess",
    ),
];

/// Classes whose natives a class-library class implements: each of its static
/// methods stands in for the method of that name and descriptor (with the
/// receiver first, as an `Object`, for an instance method) of the classes
/// listed with it.
pub const NATIVES: &[(&str, &[&str])] = &[
    (
        "java/io/CvmIO",
        &[
            "java/io/FileDescriptor",
            "java/io/FileCleanable",
            "java/io/FileInputStream",
            "java/io/FileOutputStream",
            "java/io/RandomAccessFile",
            "java/io/UnixFileSystem",
        ],
    ),
    (
        "java/lang/CvmEnv",
        &[
            "java/lang/ProcessEnvironment",
            "java/lang/Runtime",
            "java/lang/Shutdown",
            "java/lang/ProcessHandleImpl",
            "java/lang/ProcessHandleImpl$Info",
            "java/util/TimeZone",
        ],
    ),
    (
        "java/lang/CvmManagement",
        &[
            "sun/management/ManagementFactoryHelper",
            "sun/management/MemoryImpl",
            "sun/management/ThreadImpl",
            "sun/management/VMManagementImpl",
        ],
    ),
    (
        "java/lang/ref/CvmReference",
        &["java/lang/ref/Reference", "java/lang/ref/PhantomReference"],
    ),
    ("java/lang/reflect/CvmArray", &["java/lang/reflect/Array"]),
    ("java/util/zip/CvmAdler", &["java/util/zip/Adler32"]),
    (
        "java/util/zip/CvmZip",
        &[
            "java/util/zip/CRC32",
            "java/util/zip/Deflater",
            "java/util/zip/Inflater",
        ],
    ),
    ("java/net/CvmInterfaces", &["java/net/NetworkInterface"]),
    (
        "jdk/internal/reflect/CvmCaller",
        &["jdk/internal/reflect/Reflection"],
    ),
    (
        "sun/nio/fs/CvmFs",
        &[
            "sun/nio/fs/UnixNativeDispatcher",
            "sun/nio/fs/LinuxNativeDispatcher",
            "sun/nio/fs/UnixFileSystem",
            "sun/nio/fs/LinuxFileSystem",
        ],
    ),
    (
        "jdk/internal/misc/CvmVM",
        &["jdk/internal/misc/VM", "jdk/internal/perf/Perf"],
    ),
    (
        "java/net/CvmInet",
        &["java/net/InetAddress", "java/net/Inet4AddressImpl"],
    ),
    (
        "sun/nio/ch/CvmNet",
        &[
            "sun/nio/ch/Net",
            "sun/nio/ch/IOUtil",
            "sun/nio/ch/EPoll",
            "sun/nio/ch/EventFD",
            "sun/nio/ch/NativeThread",
            "sun/nio/ch/SocketDispatcher",
            "sun/nio/ch/UnixDispatcher",
            "sun/nio/ch/UnixFileDispatcherImpl",
            "sun/nio/ch/FileDispatcherImpl",
            "sun/nio/ch/FileKey",
            "sun/nio/ch/Poller",
        ],
    ),
];

/// The class implementing native `class.name` ([`NATIVES`]) with a method of
/// descriptor `desc`.
fn native_home(class: &str, name: &str, desc: &str) -> Option<&'static str> {
    type Members = HashMap<&'static str, HashSet<(String, String)>>;
    static MEMBERS: OnceLock<Members> = OnceLock::new();
    let home = NATIVES.iter().find(|(_, of)| of.contains(&class))?.0;
    let members = MEMBERS.get_or_init(|| {
        let methods = |home: &str| {
            let cf = cratonvm_reader::read_class(class_bytes(home)?).ok()?;
            // Its private methods are its own helpers.
            const PRIVATE: u16 = 0x0002;
            let stands_in = |m: &&cratonvm_reader::method::ClassFileMethod| {
                m.is_static() && m.access_flags.bits() & PRIVATE == 0
            };
            let own = cf.methods.iter().filter(stands_in);
            Some(own.map(|m| (m.name.to_string(), m.descriptor.to_string())))
                .map(|m| m.collect::<HashSet<_>>())
        };
        NATIVES
            .iter()
            .map(|(home, _)| (*home, methods(home).unwrap_or_default()))
            .collect()
    });
    let of = members.get(home)?;
    of.contains(&(name.to_string(), desc.to_string()))
        .then_some(home)
}

/// `java.base` methods cut from images: `(class prefix, method name,
/// reason)`. A matching method's body is never analyzed; it compiles to
/// a throw of `UnsupportedOperationException(reason)`. For paths an image
/// never takes but that would otherwise pull in whole subsystems. Cutting
/// `<init>` cuts the class: `new` throws, so it has no instances.
pub const CUT: &[(&str, &str, &str)] = &[
    // Images run streams sequentially (AbstractPipeline.isParallel is
    // false), a valid execution of a parallel stream; the parallel paths
    // would bring fork/join and threads.
    (
        "java/util/stream/",
        "evaluateParallel",
        "parallel stream evaluation is not supported in a native image",
    ),
    (
        "java/util/stream/",
        "opEvaluateParallel",
        "parallel stream evaluation is not supported in a native image",
    ),
    (
        "java/util/stream/",
        "opEvaluateParallelLazy",
        "parallel stream evaluation is not supported in a native image",
    ),
    (
        "java/util/stream/",
        "evaluateToNode",
        "parallel stream evaluation is not supported in a native image",
    ),
    (
        "java/net/InetAddress$HostsFileResolver",
        "<init>",
        "jdk.net.hosts.file is not supported in a native image",
    ),
    // Only with java.security.debug, which an image does not read.
    (
        "sun/security/util/Debug",
        "extraInfo",
        "security debugging is not supported in a native image",
    ),
    // An image has no named modules.
    (
        "java/lang/Module",
        "loadModuleInfoClass",
        "modules are not supported in a native image",
    ),
    // Calendars and the locale data modules.
    (
        "java/util/Formatter$FormatSpecifier",
        "printDateTime",
        "date and time conversions (%t) are not supported in a native image",
    ),
    // Arrays.sort's parallel steps (fork/join tasks), which it only takes
    // for parallelSort.
    (
        "java/util/DualPivotQuicksort$",
        "<init>",
        "parallel sorting is not supported in a native image",
    ),
];

/// Why `new class` is cut from images, if it is.
pub fn cut_class(class: &str) -> Option<&'static str> {
    cut_reason(class, "<init>")
}

/// Why method `class.name` is cut from images, if it is.
pub fn cut_reason(class: &str, name: &str) -> Option<&'static str> {
    CUT.iter()
        .find(|(prefix, n, _)| *n == name && class.starts_with(prefix))
        .map(|c| c.2)
}

/// `UnsupportedOperationException.cvmThrow(String)`: what a cut method runs.
pub const UNSUPPORTED: (&str, &str, &str) = (
    "java/lang/UnsupportedOperationException",
    "cvmThrow",
    "(Ljava/lang/String;)V",
);

/// The class-library class standing in for method `class.name desc`, and the
/// descriptor of its method: an instance method's takes the receiver first.
pub fn method_substitute(
    class: &str,
    name: &str,
    desc: &str,
    is_static: bool,
) -> Option<(&'static str, String)> {
    let own = match desc.strip_prefix('(') {
        Some(rest) if !is_static => format!("(Ljava/lang/Object;{rest}"),
        _ => desc.to_string(),
    };
    let home = METHODS
        .iter()
        .find(|(c, n, d, _)| *c == class && *n == name && *d == desc)
        .map(|m| m.3)
        .or_else(|| native_home(class, name, &own))?;
    Some((home, own))
}

/// The class file of substitute `name`, if there is one.
pub fn class_bytes(name: &str) -> Option<&'static [u8]> {
    CLASSES.iter().find(|(n, _)| *n == name).map(|(_, b)| *b)
}

pub const THROWABLE: &str = "java/lang/Throwable";
pub const ERROR: &str = "java/lang/Error";

/// Static entry points the compiler calls: `(class, name, descriptor)`.
pub const NPE: (&str, &str, &str) = (
    "java/lang/NullPointerException",
    "cvmThrow",
    "(Ljava/lang/String;)V",
);
pub const ARITHMETIC: (&str, &str, &str) = ("java/lang/ArithmeticException", "cvmThrow", "()V");
pub const AIOOBE: (&str, &str, &str) = (
    "java/lang/ArrayIndexOutOfBoundsException",
    "cvmThrow",
    "(II)V",
);
pub const CCE: (&str, &str, &str) = (
    "java/lang/ClassCastException",
    "cvmThrow",
    "(Ljava/lang/Object;Ljava/lang/String;)V",
);
pub const NEGATIVE_SIZE: (&str, &str, &str) =
    ("java/lang/NegativeArraySizeException", "cvmThrow", "(I)V");
pub const WRAP_INIT: (&str, &str, &str) = (
    "java/lang/ExceptionInInitializerError",
    "cvmWrap",
    "(Ljava/lang/Throwable;)Ljava/lang/Throwable;",
);
pub const MISSING_CLASS: (&str, &str, &str) = (
    "java/lang/NoClassDefFoundError",
    "cvmMissing",
    "(Ljava/lang/String;)V",
);
pub const NO_METHOD: (&str, &str, &str) = (
    "java/lang/NoClassDefFoundError",
    "cvmNoMethod",
    "(Ljava/lang/String;)V",
);
pub const NO_CLASS_DEF: (&str, &str, &str) = (
    "java/lang/NoClassDefFoundError",
    "cvmThrow",
    "(Ljava/lang/String;)V",
);
pub const UNCAUGHT: (&str, &str, &str) = (
    "java/lang/Throwable",
    "cvmUncaught",
    "(Ljava/lang/Throwable;)V",
);
pub const STACK_OVERFLOW: (&str, &str, &str) = ("java/lang/StackOverflowError", "cvmThrow", "()V");

/// `Class.cvmEnumValues(Class)`: compiled as a call to the builder's enum
/// dispatcher (`Body::EnumValues`).
pub const ENUM_VALUES: (&str, &str, &str) = (
    "java/lang/Class",
    "cvmEnumValues",
    "(Ljava/lang/Class;)[Ljava/lang/Object;",
);

/// The class whose `invokeExact` and `invoke` are signature polymorphic.
pub const METHOD_HANDLE: &str = "java/lang/invoke/MethodHandle";
pub const VAR_HANDLE: &str = "java/lang/invoke/VarHandle";

/// What a signature-polymorphic method handle call compiles to: the
/// arguments boxed into an `Object[]`, the call site's descriptor, and
/// whether the call is `invokeExact`; the result comes back boxed
/// (`compile::Emitter::polymorphic`).
pub const POLYMORPHIC_INVOKE: (&str, &str, &str) = (
    METHOD_HANDLE,
    "cvmInvoke",
    "([Ljava/lang/Object;Ljava/lang/String;Z)Ljava/lang/Object;",
);

/// What a `VarHandle` access compiles to: the coordinates and values boxed
/// into an `Object[]` and the access's operation ([`Polymorphic::Access`]).
pub const POLYMORPHIC_ACCESS: (&str, &str, &str) = (
    VAR_HANDLE,
    "cvmAccess",
    "([Ljava/lang/Object;I)Ljava/lang/Object;",
);

/// A signature-polymorphic call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Polymorphic {
    /// `MethodHandle.invokeExact` (exact) or `invoke`.
    Invoke { exact: bool },
    /// A `VarHandle` access mode, as `VarHandle.cvmAccess`'s operation: 0
    /// get, 1 set, 2 compareAndSet, 3 compareAndExchange, 4 getAndSet, 5
    /// getAndAdd, 6 getAndBitwiseOr, 7 getAndBitwiseAnd, 8 getAndBitwiseXor
    /// (memory-order variants are the same operation: one thread runs Java
    /// code at a time).
    Access(i32),
}

/// The signature-polymorphic call `owner.name` is, if any.
pub fn polymorphic(owner: &str, name: &str) -> Option<Polymorphic> {
    if owner == METHOD_HANDLE {
        return match name {
            "invokeExact" => Some(Polymorphic::Invoke { exact: true }),
            "invoke" => Some(Polymorphic::Invoke { exact: false }),
            _ => None,
        };
    }
    if owner != VAR_HANDLE {
        return None;
    }
    let base = name
        .strip_suffix("Acquire")
        .or_else(|| name.strip_suffix("Release"))
        .or_else(|| name.strip_suffix("Volatile"))
        .or_else(|| name.strip_suffix("Opaque"))
        .or_else(|| name.strip_suffix("Plain"))
        .unwrap_or(name);
    Some(Polymorphic::Access(match base {
        "get" => 0,
        "set" => 1,
        "compareAndSet" | "weakCompareAndSet" => 2,
        "compareAndExchange" => 3,
        "getAndSet" => 4,
        "getAndAdd" => 5,
        "getAndBitwiseOr" => 6,
        "getAndBitwiseAnd" => 7,
        "getAndBitwiseXor" => 8,
        _ => return None,
    }))
}

/// `MethodHandles.lookup()` is caller sensitive: it compiles to
/// `cvmLookup(callerClass)`.
pub const LOOKUP: (&str, &str, &str) = (
    "java/lang/invoke/MethodHandles",
    "lookup",
    "()Ljava/lang/invoke/MethodHandles$Lookup;",
);
pub const CALLER_LOOKUP: (&str, &str, &str) = (
    "java/lang/invoke/MethodHandles",
    "cvmLookup",
    "(Ljava/lang/Class;)Ljava/lang/invoke/MethodHandles$Lookup;",
);

/// `CvmReflect.cvmReflect(int, Object, Object[])`: compiled as a call to the
/// builder's reflective dispatcher (`Body::Reflect`).
pub const REFLECT: (&str, &str, &str) = (
    "jdk/internal/reflect/CvmReflect",
    "cvmReflect",
    "(ILjava/lang/Object;[Ljava/lang/Object;)Ljava/lang/Object;",
);

/// `System.cvmStoreCheck(Object, Object)`: compiled as a call to the
/// builder's store check (`Body::StoreCheck`).
pub const STORE_CHECK: (&str, &str, &str) = (
    "java/lang/System",
    "cvmStoreCheck",
    "(Ljava/lang/Object;Ljava/lang/Object;)Z",
);

pub const ARRAY_STORE: (&str, &str, &str) = (
    "java/lang/ArrayStoreException",
    "cvmThrow",
    "(Ljava/lang/Object;)V",
);

/// `monitorexit` and a synchronized method's exits.
pub const MONITOR_EXIT: (&str, &str, &str) = (
    "java/lang/Object",
    "cvmMonitorExit",
    "(Ljava/lang/Object;)V",
);

/// `monitorenter` (a substrate native that may block).
pub const MONITOR_ENTER: (&str, &str, &str) =
    ("java/lang/Object", "cvmEnter", "(Ljava/lang/Object;)V");

/// Loaded once a program reads annotations or generic signatures, which the
/// builder then writes (`World::describe`).
pub const ANNOTATIONS: &str = "jdk/internal/reflect/CvmAnnotations";
pub const GENERICS: &str = "jdk/internal/reflect/CvmGenerics";

/// `String.format` through `java.util.Formatter` (`world::full_format`).
pub const FULL_FORMAT: &str = "java/util/CvmFormat";

/// How frameworks ask, by reflection, whether they run in a native image.
pub const IMAGE_INFO: &str = "org/graalvm/nativeimage/ImageInfo";

/// `ServiceLoader`, whose providers the builder looks up (`World::register_services`).
pub const SERVICES: &str = "java/util/ServiceLoader";

/// JDK files an image embeds when it has the class that reads them, found at
/// run time under the system property `java.home` (`CvmSys.open`).
pub const JDK_FILES: &[(&str, &str)] = &[
    ("java/security/Security", "conf/security/java.security"),
    ("java/time/zone/TzdbZoneRulesProvider", "lib/tzdb.dat"),
    ("sun/security/ssl/TrustStoreManager", "lib/security/cacerts"),
    ("java/util/logging/LogManager", "conf/logging.properties"),
    ("sun/net/NetProperties", "conf/net.properties"),
    ("sun/util/calendar/ZoneInfoFile", "lib/tzdb.dat"),
];

/// Resources of java.base that a class of it reads by a computed name:
/// Unicode's normalization, direction and character data.
pub const JDK_RESOURCES: &[(&str, &str)] = &[
    (
        "jdk/internal/icu/impl/Norm2AllModes$NFCSingleton",
        "jdk/internal/icu/impl/data/icudt76b/nfc.nrm",
    ),
    (
        "jdk/internal/icu/impl/Norm2AllModes$NFKCSingleton",
        "jdk/internal/icu/impl/data/icudt76b/nfkc.nrm",
    ),
    (
        "jdk/internal/icu/impl/UBiDiProps",
        "jdk/internal/icu/impl/data/icudt76b/ubidi.icu",
    ),
    (
        "jdk/internal/icu/impl/UCharacterProperty",
        "jdk/internal/icu/impl/data/icudt76b/uprops.icu",
    ),
];

/// JDK classes that JDK code creates by name, registered with the class that
/// does: among them the standard log handler and the locale data of java.base.
pub const CREATED_BY_NAME: &[(&str, &str)] = &[
    (
        "java/net/HttpURLConnection",
        "sun/net/www/protocol/http/Handler",
    ),
    (
        "javax/net/ssl/HttpsURLConnection",
        "sun/net/www/protocol/https/Handler",
    ),
    (
        "java/net/JarURLConnection",
        "sun/net/www/protocol/jar/Handler",
    ),
    (
        "sun/security/util/KeyStoreDelegator",
        "sun/security/pkcs12/PKCS12KeyStore",
    ),
    (
        "sun/security/util/KeyStoreDelegator",
        "sun/security/provider/JavaKeyStore$JKS",
    ),
    (
        "jdk/internal/net/http/FilterFactory",
        "jdk/internal/net/http/AuthenticationFilter",
    ),
    (
        "jdk/internal/net/http/FilterFactory",
        "jdk/internal/net/http/CookieFilter",
    ),
    (
        "jdk/internal/net/http/FilterFactory",
        "jdk/internal/net/http/RedirectFilter",
    ),
    // The English locale data.
    (
        "sun/util/locale/provider/LocaleProviderAdapter",
        "sun/util/locale/provider/JRELocaleProviderAdapter",
    ),
    (
        "sun/util/locale/provider/LocaleProviderAdapter",
        "sun/util/cldr/CLDRLocaleProviderAdapter",
    ),
    (
        "sun/util/locale/provider/LocaleProviderAdapter",
        "sun/util/locale/provider/FallbackLocaleProviderAdapter",
    ),
    (
        "sun/util/locale/provider/LocaleProviderAdapter",
        "sun/text/resources/cldr/FormatData",
    ),
    (
        "sun/util/locale/provider/LocaleProviderAdapter",
        "sun/text/resources/cldr/FormatData_en",
    ),
    (
        "sun/util/locale/provider/LocaleProviderAdapter",
        "sun/util/resources/cldr/CalendarData",
    ),
    (
        "sun/util/locale/provider/LocaleProviderAdapter",
        "sun/util/resources/cldr/CurrencyNames",
    ),
    (
        "sun/util/locale/provider/LocaleProviderAdapter",
        "sun/util/resources/cldr/CurrencyNames_en",
    ),
    (
        "sun/util/locale/provider/LocaleProviderAdapter",
        "sun/util/resources/cldr/LocaleNames",
    ),
    (
        "sun/util/locale/provider/LocaleProviderAdapter",
        "sun/util/resources/cldr/LocaleNames_en",
    ),
    (
        "sun/util/locale/provider/LocaleProviderAdapter",
        "sun/util/resources/cldr/TimeZoneNames",
    ),
    (
        "sun/util/locale/provider/LocaleProviderAdapter",
        "sun/util/resources/cldr/TimeZoneNames_en",
    ),
    (
        "sun/util/locale/provider/LocaleProviderAdapter",
        "sun/text/resources/FormatData",
    ),
    (
        "sun/util/locale/provider/LocaleProviderAdapter",
        "sun/text/resources/JavaTimeSupplementary",
    ),
    (
        "sun/util/locale/provider/LocaleProviderAdapter",
        "sun/text/resources/CollationData",
    ),
    (
        "sun/util/locale/provider/LocaleProviderAdapter",
        "sun/text/resources/BreakIteratorInfo",
    ),
    (
        "sun/util/locale/provider/LocaleProviderAdapter",
        "sun/util/resources/CalendarData",
    ),
    (
        "sun/util/locale/provider/LocaleProviderAdapter",
        "sun/util/resources/CurrencyNames",
    ),
    (
        "sun/util/locale/provider/LocaleProviderAdapter",
        "sun/util/resources/LocaleNames",
    ),
    (
        "sun/util/locale/provider/LocaleProviderAdapter",
        "sun/util/resources/TimeZoneNames",
    ),
    (
        "javax/management/MBeanServerFactory",
        "javax/management/MBeanServerBuilder",
    ),
    (
        "java/util/logging/Level",
        "sun/util/logging/resources/logging",
    ),
    (
        "java/util/logging/LogManager",
        "java/util/logging/ConsoleHandler",
    ),
    (
        "java/util/logging/LogManager",
        "java/util/logging/SimpleFormatter",
    ),
];

/// The JDK's security providers, which name their algorithms' classes in
/// string constants.
pub const PROVIDERS: &[&str] = &[
    "com/sun/crypto/provider/SunJCE",
    // Not a provider, but it names the classes of certificate extensions so.
    "sun/security/x509/OIDMap",
    "sun/security/ec/SunEC",
    "sun/security/provider/SunEntries",
    "sun/security/rsa/SunRsaSignEntries",
    "sun/security/ssl/HybridProvider$ProviderImpl",
    "sun/security/ssl/SunJSSE",
];

/// Classes of this package are what Quarkus's build wrote down to run at the
/// start of the program, or on GraalVM while the image is built: the classes
/// they name in string constants are created by those names.
pub const RECORDED: &str = "io/quarkus/runner/recorded/";

/// A class and the one to initialize before it: they need each other, and a
/// JVM has long initialized the second, which its own start needs.
pub const INIT_FIRST: (&str, &str) = (
    "jdk/internal/constant/PrimitiveClassDescImpl",
    "java/lang/constant/ConstantDescs",
);

/// What a program asks for an algorithm, and the type of the classes that
/// implement one.
pub const ENGINES: &[(&str, &str)] = &[
    (
        "java/security/AlgorithmParameterGenerator",
        "java/security/AlgorithmParameterGeneratorSpi",
    ),
    (
        "java/security/AlgorithmParameters",
        "java/security/AlgorithmParametersSpi",
    ),
    ("java/security/KeyFactory", "java/security/KeyFactorySpi"),
    (
        "java/security/KeyPairGenerator",
        "java/security/KeyPairGeneratorSpi",
    ),
    ("java/security/KeyStore", "java/security/KeyStoreSpi"),
    (
        "java/security/MessageDigest",
        "java/security/MessageDigestSpi",
    ),
    (
        "java/security/SecureRandom",
        "java/security/SecureRandomSpi",
    ),
    ("java/security/Signature", "java/security/SignatureSpi"),
    (
        "java/security/cert/CertificateFactory",
        "java/security/cert/CertificateFactorySpi",
    ),
    (
        "java/security/cert/CertificateFactory",
        "sun/security/x509/Extension",
    ),
    (
        "java/security/cert/CertPathBuilder",
        "java/security/cert/CertPathBuilderSpi",
    ),
    (
        "java/security/cert/CertPathValidator",
        "java/security/cert/CertPathValidatorSpi",
    ),
    (
        "java/security/cert/CertStore",
        "java/security/cert/CertStoreSpi",
    ),
    ("javax/crypto/Cipher", "javax/crypto/CipherSpi"),
    ("javax/crypto/KDF", "javax/crypto/KDFSpi"),
    ("javax/crypto/KEM", "javax/crypto/KEMSpi"),
    ("javax/crypto/KeyAgreement", "javax/crypto/KeyAgreementSpi"),
    ("javax/crypto/KeyGenerator", "javax/crypto/KeyGeneratorSpi"),
    ("javax/crypto/Mac", "javax/crypto/MacSpi"),
    (
        "javax/crypto/SecretKeyFactory",
        "javax/crypto/SecretKeyFactorySpi",
    ),
    (
        "javax/net/ssl/KeyManagerFactory",
        "javax/net/ssl/KeyManagerFactorySpi",
    ),
    ("javax/net/ssl/SSLContext", "javax/net/ssl/SSLContextSpi"),
    (
        "javax/net/ssl/TrustManagerFactory",
        "javax/net/ssl/TrustManagerFactorySpi",
    ),
];

/// What starts the thread that handles cleared references
/// (`gc::ImageMeta::reference_handler`); in images where something can wait
/// for them.
pub const REFERENCES: (&str, &str, &str) = ("java/lang/ref/CvmReference", "start", "()V");

/// What runs the shutdown hooks when a program ends (`gc::ImageMeta::shutdown`).
pub const SHUTDOWN: (&str, &str, &str) = ("java/lang/Shutdown", "shutdown", "()V");

/// What starts the thread that runs them on a signal (`gc::ImageMeta::signals`).
pub const SIGNALS: (&str, &str, &str) = ("java/lang/CvmSignals", "start", "()V");

/// What the runtime throws with (`gc::ImageMeta::out_of_memory`).
pub const OUT_OF_MEMORY: (&str, &str, &str) = ("java/lang/OutOfMemoryError", "cvmThrow", "()V");

/// What a started thread runs (`gc::ImageMeta::thread_run`).
pub const THREAD_RUN: (&str, &str, &str) = ("java/lang/Thread", "cvmRun", "(Ljava/lang/Thread;)V");

/// Every entry point, reachable in every image.
/// Takes the `-Dname=value` options off `main`'s arguments.
pub const OPTIONS: (&str, &str, &str) = (
    "java/lang/System",
    "cvmOptions",
    "([Ljava/lang/String;)[Ljava/lang/String;",
);

pub const ENTRY_POINTS: [(&str, &str, &str); 16] = [
    OPTIONS,
    OUT_OF_MEMORY,
    NO_METHOD,
    NPE,
    ARITHMETIC,
    AIOOBE,
    CCE,
    NEGATIVE_SIZE,
    WRAP_INIT,
    NO_CLASS_DEF,
    MISSING_CLASS,
    UNCAUGHT,
    STACK_OVERFLOW,
    ARRAY_STORE,
    UNSUPPORTED,
    MONITOR_EXIT,
];
