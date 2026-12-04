import java.lang.module.Configuration;
import java.lang.module.ModuleFinder;
import java.lang.module.ResolvedModule;
import java.net.URI;
import java.nio.file.Path;
import java.util.List;
import java.util.ServiceLoader;
import java.util.Set;

/**
 * Real-JDK corpus: a class defined by a child {@code ModuleLayer}'s loader is a
 * member of its layer module, and {@code ServiceLoader} finds that module's
 * providers (Tomcat {@code TestLogFactory}'s module-provider discovery).
 *
 * A fresh copy of {@code cratonvm.jdkonly.svc} (the module {@code RJdkModule}
 * puts on the module path) is defined in a child layer with one new loader, so
 * no extra build input is needed. Before the fix CratonVM answered the boot
 * layer's copy of the module for such a class (same name), or the loader's
 * unnamed module for a layer module of a name the boot layer lacks, and every
 * provider lookup below failed.
 */
public class RJdkLayerService {
    static final String MODULE = "cratonvm.jdkonly.svc";
    static int checks;

    static void check(boolean c, String m) {
        checks++;
        if (!c) {
            throw new AssertionError(m);
        }
    }

    public static void main(String[] args) throws Exception {
        ResolvedModule boot = ModuleLayer.boot().configuration().findModule(MODULE).orElse(null);
        check(boot != null, MODULE + " is not on the module path -- was --module-path/--add-modules passed?");
        URI location = boot.reference().location().orElse(null);
        check(location != null, "the module path entry has a location");
        Path dir = Path.of(location).getParent();

        // `before` = the module's own directory: the child layer defines its own copy.
        Configuration cf = ModuleLayer.boot().configuration()
                .resolve(ModuleFinder.of(dir), ModuleFinder.of(), Set.of(MODULE));
        ModuleLayer layer = ModuleLayer.boot()
                .defineModulesWithOneLoader(cf, ClassLoader.getPlatformClassLoader());
        ClassLoader loader = layer.findLoader(MODULE);
        Module layerModule = layer.findModule(MODULE).orElseThrow();
        Module bootModule = ModuleLayer.boot().findModule(MODULE).orElseThrow();

        Class<?> greeter = loader.loadClass("com.cratonvm.jdkonly.svc.Greeter");
        check(greeter.getClassLoader() == loader, "defined by the layer's loader");
        check(greeter.getModule().isNamed(), "a layer class is in a named module");
        check(greeter.getModule() == layerModule, "a layer class is in its LAYER module");
        check(greeter.getModule() != bootModule, "not in the boot layer's same-named copy");
        System.out.println("CK RJdkLayerService module=" + greeter.getModule().getName()
                + " layerModule=" + (greeter.getModule() == layerModule));

        List<String> byLayer = ServiceLoader.load(layer, greeter).stream()
                .map(p -> p.type().getName()).sorted().toList();
        System.out.println("CK RJdkLayerService loadLayer=" + byLayer);
        // Through a child of the layer loader, as Tomcat's LogFactory asks.
        ClassLoader child = new ClassLoader(loader) { };
        List<String> byLoader = ServiceLoader.load(greeter, child).stream()
                .map(p -> p.type().getName() + "@" + (p.type().getModule() == layerModule))
                .sorted().toList();
        System.out.println("CK RJdkLayerService loadChildLoader=" + byLoader);
        check(!byLayer.isEmpty() && !byLoader.isEmpty(), "the layer module's providers are found");
        System.out.println("PASS RJdkLayerService (" + checks + " checks)");
    }
}
