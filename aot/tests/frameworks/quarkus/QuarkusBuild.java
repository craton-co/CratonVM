// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

import io.quarkus.bootstrap.app.AugmentResult;
import io.quarkus.bootstrap.app.CuratedApplication;
import io.quarkus.bootstrap.app.QuarkusBootstrap;
import io.quarkus.bootstrap.model.ApplicationModel;
import io.quarkus.bootstrap.model.ApplicationModelBuilder;
import io.quarkus.bootstrap.model.MutableJarApplicationModel;
import io.quarkus.maven.dependency.ResolvedDependency;
import io.quarkus.maven.dependency.ResolvedDependencyBuilder;
import java.io.InputStream;
import java.io.ObjectInputStream;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.HashMap;
import java.util.Map;
import java.util.Properties;
import java.util.Set;

// QuarkusBuild <a Quarkus mutable application> <classes> <output>: the native sources
// of an application with Quarkus REST and Jackson, from that one's jars.
public class QuarkusBuild {
    /** Artifacts such an application does without. */
    private static final String OTHERS = "keycloak|hibernate|infinispan|jgroups|opentelemetry|micrometer|agroal|jdbc|narayana|liquibase|o"
            + "penapi|open-api|swagger|health|grpc|elytron|jaxb|xmlsec|xmlbind|saml|h2|mysql|mariadb|mssql|pos"
            + "tgres|oracle|datasource|panache|persistence|prometheus|logging-json|jsonp|caffeine|twitter|free"
            + "marker|zxing|mail|protobuf|webauthn|dbus|bouncycastle|nashorn|httpcomponents|santuario|jts|open"
            + "csv|picocli|validator|credentials|websockets|titanium|jnr|jna|guava|antlr|rxjava|slf4j-jboss|ow"
            + "asp|uap|snakeyaml|stax|staxex|saaj|txw2|activation|perfmark|HdrHist|Latency|brotli|jctools-X|ua"
            + "-parser|urdna|yaml";

    public static void main(String[] a) throws Exception {
        Path root = Path.of(a[0]).toAbsolutePath();
        ApplicationModel from;
        try (ObjectInputStream in = new ObjectInputStream(
                Files.newInputStream(root.resolve("lib/deployment/appmodel.dat")))) {
            from = ((MutableJarApplicationModel) in.readObject()).getAppModel(root);
        }
        Map<String, ResolvedDependency> all = new HashMap<>();
        for (ResolvedDependency d : from.getDependencies()) {
            all.put(d.getGroupId() + ":" + d.getArtifactId(), d);
        }
        java.util.regex.Pattern not = java.util.regex.Pattern.compile(OTHERS);
        Set<String> wanted = new java.util.TreeSet<>();
        for (String k : all.keySet()) {
            if (!not.matcher(k).find()) {
                wanted.add(k);
            }
        }
        System.out.println(all.size() + " in the model, " + wanted.size() + " wanted");
        ApplicationModelBuilder b = new ApplicationModelBuilder();
        b.setPlatformImports(from.getPlatforms());
        b.setAppArtifact(ResolvedDependencyBuilder.newInstance().setGroupId("demo").setArtifactId("shop").setVersion("1")
                .setType("jar").setResolvedPath(Path.of(a[1]).toAbsolutePath()));
        Files.createDirectories(Path.of(a[2]));
        for (String k : wanted) {
            ResolvedDependency d = all.get(k);
            ResolvedDependencyBuilder r = ResolvedDependencyBuilder.newInstance();
            r.setGroupId(d.getGroupId());
            r.setArtifactId(d.getArtifactId());
            r.setClassifier(d.getClassifier());
            r.setType(d.getType());
            r.setVersion(d.getVersion());
            r.setFlags(d.getFlags());
            r.setResolvedPaths(d.getResolvedPaths());
            r.setDependencies(d.getDependencies());
            b.addDependency(r);
            if (d.isRuntimeExtensionArtifact()) {
                for (Path p : d.getResolvedPaths()) {
                    try (java.util.zip.ZipFile z = new java.util.zip.ZipFile(p.toFile())) {
                        java.util.zip.ZipEntry e = z.getEntry("META-INF/quarkus-extension.properties");
                        if (e != null) {
                            Properties x = new Properties();
                            try (InputStream in = z.getInputStream(e)) {
                                x.load(in);
                            }
                            b.handleExtensionProperties(x, d.getKey());
                            String cap = x.getProperty("provides-capabilities");
                            String req = x.getProperty("requires-capabilities");
                            if (cap != null || req != null) {
                                b.addExtensionCapabilities(io.quarkus.bootstrap.model.CapabilityContract
                                        .of(d.toCompactCoords(), cap, req));
                            }
                        }
                    }
                }
            }
        }
        ApplicationModel model = b.build();
        Properties p = new Properties();
        p.setProperty("quarkus.native.enabled", "true");
        p.setProperty("quarkus.native.sources-only", "true");
        p.setProperty("quarkus.package.jar.enabled", "false");
        p.forEach((k, v) -> System.setProperty((String) k, (String) v));
        QuarkusBootstrap boot = QuarkusBootstrap.builder().setAppArtifact(model.getAppArtifact()).setExistingModel(model)
                .setRebuild(false).setBuildSystemProperties(p).setBaseName("shop").setApplicationRoot(Path.of(a[1]).toAbsolutePath())
                .setTargetDirectory(Path.of(a[2]).toAbsolutePath()).setProjectRoot(Path.of(a[2]).toAbsolutePath())
                .setLocalProjectDiscovery(false).setBaseClassLoader(QuarkusBuild.class.getClassLoader()).build();
        try (CuratedApplication c = boot.bootstrap()) {
            AugmentResult r = c.createAugmentor().createProductionApplication();
            System.out.println(r.getJar() == null ? r.getResults() : r.getJar().getPath());
        }
    }
}
