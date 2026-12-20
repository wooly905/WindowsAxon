using System.Buffers;
using System.Net.WebSockets;
using System.Text.Json;

namespace WindowsAxon.Mesh.Central;

/// <summary>One received WebSocket message: a JSON envelope or a binary stream chunk frame.</summary>
public sealed record MeshFrame(MeshEnvelope? Envelope, byte[]? Binary);

/// <summary>Thread-safe JSON envelope framing over a WebSocket.</summary>
public sealed class WebSocketJsonChannel(WebSocket socket) : IDisposable
{
    private const int MaxMessageBytes = 4 * 1024 * 1024;
    private readonly SemaphoreSlim _sendLock = new(1, 1);

    public WebSocketState State => socket.State;

    public Task SendAsync(MeshEnvelope envelope, CancellationToken cancellationToken) =>
        SendCoreAsync(JsonSerializer.SerializeToUtf8Bytes(envelope, MeshEnvelope.JsonOptions),
                      WebSocketMessageType.Text,
                      cancellationToken);

    public Task SendBinaryAsync(ReadOnlyMemory<byte> frame, CancellationToken cancellationToken) =>
        SendCoreAsync(frame, WebSocketMessageType.Binary, cancellationToken);

    private async Task SendCoreAsync(ReadOnlyMemory<byte> bytes,
                                     WebSocketMessageType type,
                                     CancellationToken cancellationToken)
    {
        await _sendLock.WaitAsync(cancellationToken);
        try
        {
            if (socket.State != WebSocketState.Open)
            {
                throw new WebSocketException("WebSocket is not open.");
            }

            await socket.SendAsync(bytes, type, endOfMessage: true, cancellationToken);
        }
        finally
        {
            _sendLock.Release();
        }
    }

    /// <summary>Receives the next JSON envelope and skips binary frames.</summary>
    public async Task<MeshEnvelope?> ReceiveAsync(CancellationToken cancellationToken)
    {
        while (true)
        {
            var frame = await ReceiveFrameAsync(cancellationToken);

            if (frame is null || frame.Envelope is not null)
            {
                return frame?.Envelope;
            }
        }
    }

    /// <summary>Receives the next message; returns null when the socket closes.</summary>
    public async Task<MeshFrame?> ReceiveFrameAsync(CancellationToken cancellationToken)
    {
        var buffer = ArrayPool<byte>.Shared.Rent(64 * 1024);
        try
        {
            using var stream = new MemoryStream();
            WebSocketMessageType type;

            while (true)
            {
                var result = await socket.ReceiveAsync(buffer, cancellationToken);

                if (result.MessageType == WebSocketMessageType.Close)
                {
                    return null;
                }

                type = result.MessageType;

                if (stream.Length + result.Count > MaxMessageBytes)
                {
                    throw new InvalidOperationException("Mesh message exceeded maximum allowed size.");
                }

                stream.Write(buffer, 0, result.Count);

                if (result.EndOfMessage)
                {
                    break;
                }
            }

            if (type == WebSocketMessageType.Binary)
            {
                return new MeshFrame(null, stream.ToArray());
            }

            if (stream.Length == 0)
            {
                return null;
            }

            stream.Position = 0;
            var envelope = await JsonSerializer.DeserializeAsync<MeshEnvelope>(stream,
                                                                               MeshEnvelope.JsonOptions,
                                                                               cancellationToken);

            return envelope is null ? null : new MeshFrame(envelope, null);
        }
        finally
        {
            ArrayPool<byte>.Shared.Return(buffer);
        }
    }

    public async Task CloseAsync(WebSocketCloseStatus status, string description, CancellationToken cancellationToken)
    {
        if (socket.State is WebSocketState.Open or WebSocketState.CloseReceived)
        {
            try
            {
                await socket.CloseAsync(status, description, cancellationToken);
            }
            catch (WebSocketException)
            {
            }
            catch (OperationCanceledException)
            {
            }
            // The connection loop can dispose the socket after the state check.
            catch (ObjectDisposedException)
            {
            }
        }
    }

    public void Dispose() => _sendLock.Dispose();
}

