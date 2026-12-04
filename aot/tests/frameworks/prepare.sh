#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
# Copyright 2024-2026 Craton Software Company
#
# Prepare the framework applications for aot/tests/native_image.rs, which finds
# them in the directory CRATONVM_FRAMEWORKS_DIR names:
#
#   prepare.sh spring <directory of Spring Framework jars> <that directory>
#   prepare.sh boot <directory of Spring Boot web starter jars> <that directory>
#   prepare.sh quarkus <a Quarkus application of type mutable-jar> <that directory>
#
# Each framework's own ahead-of-time build runs here, on the JVM: it generates
# the code and the reachability metadata that images are built from.
set -e
# Git Bash on Windows too, whose Java wants its own paths.
if command -v cygpath > /dev/null; then
    sep=';'
    full() { cygpath -am "$1"; }
else
    sep=':'
    full() { (cd "$1" && pwd); }
fi
here=$(full "$(dirname "$0")")
from=$(full "$2")
mkdir -p "$3"
out=$(full "$3")/$1
rm -rf "$out"
mkdir -p "$out/classes"
sources() { find "$1" -name "*.java"; }
compile() { javac -nowarn -parameters -g -proc:none -cp "$1" -d "$out/classes" $2; }

case $1 in
spring | boot)
    cp -r "$from" "$out/lib"
    compile "$out/lib/*" "$(sources "$here/$1/src")"
    cp -r "$here/$1/res/." "$out/classes/"
    aot=$(full "$(mktemp -d)")
    if [ "$1" = spring ]; then
        java -cp "$out/classes$sep$out/lib/*" demo.AotRun "$aot"
    else
        java -cp "$out/classes$sep$out/lib/*" org.springframework.boot.SpringApplicationAotProcessor \
            shop.ShopApplication "$aot/src" "$aot/res" "$aot/classes" shop shop
    fi
    [ -d "$aot/classes" ] && cp -r "$aot/classes/." "$out/classes/"
    cp -r "$aot/res/." "$out/classes/"
    compile "$out/classes$sep$out/lib/*" "$(sources "$aot/src")"
    rm -rf "$aot"
    ;;
quarkus)
    build="$from/lib/deployment/*$sep$from/lib/boot/*$sep$from/lib/main/*"
    tool=$(full "$(mktemp -d)")
    javac -nowarn -d "$tool" -cp "$build" "$here/quarkus/QuarkusBuild.java"
    compile "$build" "$(sources "$here/quarkus/src")"
    cp -r "$here/quarkus/res/." "$out/classes/"
    java -cp "$tool$sep$build" QuarkusBuild "$from" "$out/classes" "$tool/app"
    rm -r "$out/classes"
    cp -r "$tool/app/native-sources/." "$out/"
    rm -rf "$tool"
    ;;
esac
