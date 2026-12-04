import io.netty.bootstrap.Bootstrap;
import io.netty.bootstrap.ServerBootstrap;
import io.netty.buffer.Unpooled;
import io.netty.channel.Channel;
import io.netty.channel.ChannelFutureListener;
import io.netty.channel.ChannelHandlerContext;
import io.netty.channel.ChannelInitializer;
import io.netty.channel.EventLoopGroup;
import io.netty.channel.SimpleChannelInboundHandler;
import io.netty.channel.nio.NioEventLoopGroup;
import io.netty.channel.socket.SocketChannel;
import io.netty.channel.socket.nio.NioServerSocketChannel;
import io.netty.channel.socket.nio.NioSocketChannel;
import io.netty.handler.codec.http.DefaultFullHttpRequest;
import io.netty.handler.codec.http.DefaultFullHttpResponse;
import io.netty.handler.codec.http.FullHttpRequest;
import io.netty.handler.codec.http.FullHttpResponse;
import io.netty.handler.codec.http.HttpClientCodec;
import io.netty.handler.codec.http.HttpContentCompressor;
import io.netty.handler.codec.http.HttpContentDecompressor;
import io.netty.handler.codec.http.HttpHeaderNames;
import io.netty.handler.codec.http.HttpMethod;
import io.netty.handler.codec.http.HttpObjectAggregator;
import io.netty.handler.codec.http.HttpResponseStatus;
import io.netty.handler.codec.http.HttpServerCodec;
import io.netty.handler.codec.http.HttpUtil;
import io.netty.handler.codec.http.HttpVersion;
import io.netty.handler.codec.http.QueryStringDecoder;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.atomic.AtomicInteger;

/** A Netty HTTP server and its clients. */
public class NettyMain {
    static final AtomicInteger SERVED = new AtomicInteger();

    static class Server extends SimpleChannelInboundHandler<FullHttpRequest> {
        @Override
        protected void channelRead0(ChannelHandlerContext ctx, FullHttpRequest request) {
            QueryStringDecoder uri = new QueryStringDecoder(request.uri());
            HttpResponseStatus status = HttpResponseStatus.OK;
            String body;
            switch (uri.path()) {
                case "/hello" -> body = "Hello, " + uri.parameters().getOrDefault("name", List.of("world")).get(0);
                case "/echo" -> body = request.method() + ":" + request.content().toString(StandardCharsets.UTF_8);
                default -> {
                    status = HttpResponseStatus.NOT_FOUND;
                    body = "no " + uri.path();
                }
            }
            FullHttpResponse response = new DefaultFullHttpResponse(HttpVersion.HTTP_1_1, status,
                    Unpooled.copiedBuffer(body, StandardCharsets.UTF_8));
            response.headers().set(HttpHeaderNames.CONTENT_TYPE, "text/plain; charset=UTF-8");
            HttpUtil.setContentLength(response, response.content().readableBytes());
            SERVED.incrementAndGet();
            ctx.writeAndFlush(response);
        }

        @Override
        public void exceptionCaught(ChannelHandlerContext ctx, Throwable cause) {
            cause.printStackTrace();
            ctx.close();
        }
    }

    static class Client extends SimpleChannelInboundHandler<FullHttpResponse> {
        final int id;
        final int requests;
        final CountDownLatch done;
        final AtomicInteger good;
        int sent;

        Client(int id, int requests, CountDownLatch done, AtomicInteger good) {
            this.id = id;
            this.requests = requests;
            this.done = done;
            this.good = good;
        }

        void send(ChannelHandlerContext ctx) {
            DefaultFullHttpRequest r = new DefaultFullHttpRequest(HttpVersion.HTTP_1_1, HttpMethod.POST, "/echo",
                    Unpooled.copiedBuffer("client " + id + " request " + sent, StandardCharsets.UTF_8));
            r.headers().set(HttpHeaderNames.HOST, "localhost");
            if (id % 2 == 0) {
                r.headers().set(HttpHeaderNames.ACCEPT_ENCODING, id % 4 == 0 ? "gzip" : "deflate");
            }
            HttpUtil.setContentLength(r, r.content().readableBytes());
            ctx.writeAndFlush(r);
        }

        @Override
        public void channelActive(ChannelHandlerContext ctx) {
            send(ctx);
        }

        @Override
        protected void channelRead0(ChannelHandlerContext ctx, FullHttpResponse response) {
            if (response.content().toString(StandardCharsets.UTF_8)
                    .equals("POST:client " + id + " request " + sent)) {
                good.incrementAndGet();
            }
            if (++sent < requests) {
                send(ctx);
            } else {
                ctx.close().addListener((ChannelFutureListener) f -> done.countDown());
            }
        }
    }

    static void get(int port, String... paths) throws Exception {
        try (java.net.Socket s = new java.net.Socket(InetAddress.getLoopbackAddress(), port)) {
            for (String path : paths) {
                s.getOutputStream().write(("GET " + path + " HTTP/1.1\r\nHost: x\r\n\r\n").getBytes());
                byte[] b = new byte[4096];
                StringBuilder text = new StringBuilder();
                while (!text.toString().contains("\r\n\r\n") || !text.toString().endsWith("!")
                        && !text.toString().contains("no /") && !text.toString().contains("Hello, ")) {
                    text.append(new String(b, 0, s.getInputStream().read(b), StandardCharsets.UTF_8));
                }
                System.out.println(text.toString().replace("\r\n", " | "));
            }
        }
    }

    public static void main(String[] args) throws Exception {
        EventLoopGroup boss = new NioEventLoopGroup(1);
        EventLoopGroup workers = new NioEventLoopGroup(4);
        try {
            Channel server = new ServerBootstrap().group(boss, workers).channel(NioServerSocketChannel.class)
                    .childHandler(new ChannelInitializer<SocketChannel>() {
                        @Override
                        protected void initChannel(SocketChannel ch) {
                            ch.pipeline().addLast(new HttpServerCodec(), new HttpContentCompressor(0),
                                    new HttpObjectAggregator(65536), new Server());
                        }
                    }).bind(InetAddress.getLoopbackAddress(), 0).sync().channel();
            int port = ((InetSocketAddress) server.localAddress()).getPort();
            get(port, "/hello?name=Netty%20user", "/nowhere");
            int clients = 40;
            int requests = 50;
            CountDownLatch done = new CountDownLatch(clients);
            AtomicInteger good = new AtomicInteger();
            List<Integer> ids = new ArrayList<>();
            for (int i = 0; i < clients; i++) {
                int id = i;
                ids.add(id);
                new Bootstrap().group(workers).channel(NioSocketChannel.class)
                        .handler(new ChannelInitializer<SocketChannel>() {
                            @Override
                            protected void initChannel(SocketChannel ch) {
                                ch.pipeline().addLast(new HttpClientCodec(), new HttpContentDecompressor(),
                                        new HttpObjectAggregator(65536),
                                        new Client(id, requests, done, good));
                            }
                        }).connect(InetAddress.getLoopbackAddress(), port);
            }
            done.await();
            System.out.println(good.get() + " of " + clients * requests + " answers right, " + SERVED.get()
                    + " requests served");
            server.close().sync();
        } finally {
            boss.shutdownGracefully(0, 1, java.util.concurrent.TimeUnit.SECONDS).sync();
            workers.shutdownGracefully(0, 1, java.util.concurrent.TimeUnit.SECONDS).sync();
        }
        System.out.println("closed");
    }
}
