// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.util.stream;

import java.util.function.IntFunction;

// Native-image method substitutes (aot/src/classlib.rs, METHODS) for the
// Nodes.flatten family: a node has children only when parallel evaluation
// built it, which images never do (CvmStreams), and the JDK flattens such
// trees with fork/join tasks.
final class CvmNodes {
    private CvmNodes() {
    }

    static <T> Node<T> flatten(Node<T> node, IntFunction<T[]> generator) {
        return flat(node);
    }

    static Node.OfInt flattenInt(Node.OfInt node) {
        return flat(node);
    }

    static Node.OfLong flattenLong(Node.OfLong node) {
        return flat(node);
    }

    static Node.OfDouble flattenDouble(Node.OfDouble node) {
        return flat(node);
    }

    private static <N extends Node<?>> N flat(N node) {
        if (node.getChildCount() > 0) {
            throw new UnsupportedOperationException("parallel stream evaluation is not supported in a native image");
        }
        return node;
    }
}
