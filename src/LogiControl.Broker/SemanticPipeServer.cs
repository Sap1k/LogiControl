// SPDX-License-Identifier: GPL-3.0-or-later

using System.IO.Pipes;
using LogiControl.Client;
using LogiControl.Protocol;

namespace LogiControl.Broker;

public sealed class SemanticPipeServer
{
    private readonly BrokerSessionCoordinator coordinator;
    private readonly EffectRuntime runtime;
    private readonly Func<bool> deviceReady;
    private readonly Func<string, bool> bindDevice;
    private readonly Func<IReadOnlyList<WheelCandidateInfo>> wheelCandidates;
    private readonly Func<ulong, bool> selectWheel;
    private readonly Func<RuntimeSettings, BrokerResult> setRuntimeSettings;
    private readonly BrokerControlService? controlService;
    private readonly string pipeName;

    public SemanticPipeServer(BrokerSessionCoordinator coordinator, EffectRuntime runtime, bool deviceReady = false, string pipeName = BrokerConstants.PipeName)
        : this(coordinator, runtime, _ => deviceReady, () => deviceReady, static () => [], static _ => false, pipeName: pipeName)
    {
    }

    public SemanticPipeServer(
        BrokerSessionCoordinator coordinator,
        EffectRuntime runtime,
        bool deviceReady,
        BrokerControlService controlService,
        string pipeName = BrokerConstants.PipeName)
        : this(
            coordinator,
            runtime,
            _ => deviceReady,
            () => deviceReady,
            static () => [],
            static id => id is 0 or 1,
            controlService: controlService,
            pipeName: pipeName)
    {
    }

    public SemanticPipeServer(BrokerSessionCoordinator coordinator, EffectRuntime runtime, Func<bool> deviceReady)
        : this(coordinator, runtime, _ => deviceReady(), deviceReady, static () => [], static _ => false)
    {
    }

    public SemanticPipeServer(
        BrokerSessionCoordinator coordinator,
        EffectRuntime runtime,
        BrokerDeviceManager manager)
        : this(coordinator, runtime, manager, null)
    {
    }

    public SemanticPipeServer(
        BrokerSessionCoordinator coordinator,
        EffectRuntime runtime,
        BrokerDeviceManager manager,
        BrokerControlService? controlService)
        : this(
            coordinator,
            runtime,
            manager.CanBindPath,
            () => manager.IsDeviceReady,
            () => manager.GetCandidates().Select(static candidate => new WheelCandidateInfo(
                candidate.DeviceId.Value,
                candidate.Model,
                candidate.DisplayName,
                candidate.VersionNumber,
                candidate.PresentedProductId,
                candidate.DevicePath,
                (byte)candidate.LifecycleState,
                candidate.IsSelected,
                candidate.IsReady,
                candidate.ConfigurationId)).ToArray(),
            id => manager.SelectAsync(new WheelDeviceId(id)).GetAwaiter().GetResult(),
            manager.SetRuntimeSettings,
            controlService)
    {
    }

    private SemanticPipeServer(
        BrokerSessionCoordinator coordinator,
        EffectRuntime runtime,
        Func<string, bool> bindDevice,
        Func<bool> deviceReady,
        Func<IReadOnlyList<WheelCandidateInfo>> wheelCandidates,
        Func<ulong, bool> selectWheel,
        Func<RuntimeSettings, BrokerResult>? setRuntimeSettings = null,
        BrokerControlService? controlService = null,
        string pipeName = BrokerConstants.PipeName)
    {
        this.coordinator = coordinator;
        this.runtime = runtime;
        this.deviceReady = deviceReady ?? throw new ArgumentNullException(nameof(deviceReady));
        this.bindDevice = bindDevice ?? throw new ArgumentNullException(nameof(bindDevice));
        this.wheelCandidates = wheelCandidates ?? throw new ArgumentNullException(nameof(wheelCandidates));
        this.selectWheel = selectWheel ?? throw new ArgumentNullException(nameof(selectWheel));
        this.setRuntimeSettings = setRuntimeSettings ?? coordinator.SetRuntimeSettings;
        this.controlService = controlService;
        this.pipeName = pipeName;
    }

    public async Task RunAsync(CancellationToken cancellationToken)
    {
        var connections = new HashSet<Task>();
        while (!cancellationToken.IsCancellationRequested)
        {
            var pipe = new NamedPipeServerStream(
                pipeName,
                PipeDirection.InOut,
                NamedPipeServerStream.MaxAllowedServerInstances,
                PipeTransmissionMode.Byte,
                PipeOptions.Asynchronous | PipeOptions.CurrentUserOnly,
                IpcFrameCodec.MaximumFrameLength,
                IpcFrameCodec.MaximumFrameLength);
            try
            {
                await pipe.WaitForConnectionAsync(cancellationToken).ConfigureAwait(false);
            }
            catch
            {
                await pipe.DisposeAsync().ConfigureAwait(false);
                throw;
            }

            Task connection = HandleConnectionAsync(pipe, cancellationToken);
            connections.Add(connection);
            connections.RemoveWhere(static task => task.IsCompleted);
        }

        await Task.WhenAll(connections).ConfigureAwait(false);
    }

    private async Task HandleConnectionAsync(NamedPipeServerStream pipe, CancellationToken cancellationToken)
    {
        string? clientExecutablePath = ClientProcessIdentity.TryGetExecutablePath(pipe);
        var dispatcher = new BrokerRequestDispatcher(
            coordinator,
            runtime,
            bindDevice,
            deviceReady,
            wheelCandidates,
            selectWheel,
            setRuntimeSettings,
            controlService,
            clientExecutablePath);
        try
        {
            while (pipe.IsConnected && !cancellationToken.IsCancellationRequested)
            {
                IpcFrame? request = await IpcFrameStream.ReadAsync(pipe, cancellationToken).ConfigureAwait(false);
                if (request is null)
                {
                    break;
                }

                IpcFrame response = dispatcher.Dispatch(request.Value);
                await IpcFrameStream.WriteAsync(pipe, response.Header, response.Payload, cancellationToken).ConfigureAwait(false);
                if (dispatcher.ShutdownRequested)
                {
                    controlService?.CompleteShutdown();
                    break;
                }
                if (request.Value.Header.MessageType == IpcMessageType.CloseSession)
                {
                    break;
                }
            }
        }
        catch (Exception exception) when (exception is IOException or EndOfStreamException or OperationCanceledException)
        {
        }
        finally
        {
            dispatcher.CloseAfterTransportLoss();
            await pipe.DisposeAsync().ConfigureAwait(false);
        }
    }
}
