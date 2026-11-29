// SPDX-License-Identifier: GPL-3.0-or-later

using System.Text.Json;
using System.Security.Cryptography;
using System.Text;
using LogiControl.Protocol;

namespace LogiControl.Broker;

public sealed class BrokerProfileStore
{
    public const int MaximumProfilesPerWheel = 256;
    public const int MaximumRecentApplications = 50;
    public const int MaximumWheels = 64;
    public const int MaximumStoreBytes = 4 * 1024 * 1024;

    private static readonly JsonSerializerOptions JsonOptions = new(JsonSerializerDefaults.Web)
    {
        WriteIndented = true,
    };

    private readonly object gate = new();
    private readonly string path;
    private ProfileDocument document;

    public BrokerProfileStore(string? path = null)
    {
        this.path = path ?? Path.Combine(
            Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData),
            "LogiControl",
            "profiles.v1.json");
        document = Load();
    }

    public string StoragePath => path;

    public IReadOnlyList<(Guid ConfigurationId, WheelModel Model, string DisplayName, bool HasIdentityConflict)> GetWheelConfigurations()
    {
        lock (gate)
        {
            return document.Wheels.Select(wheel => (
                wheel.ConfigurationId,
                wheel.Model,
                wheel.DisplayName,
                document.Wheels.Any(other =>
                    other.ConfigurationId != wheel.ConfigurationId &&
                    other.Model == wheel.Model &&
                    other.VersionNumber == wheel.VersionNumber &&
                    wheel.AliasHashes.Intersect(other.AliasHashes, StringComparer.Ordinal).Any())))
                .ToArray();
        }
    }

    public WheelConfigurationResolution ResolveWheelConfiguration(
        WheelModel model,
        ushort revision,
        string displayName,
        IReadOnlyList<string> aliases)
    {
        ArgumentNullException.ThrowIfNull(aliases);
        string[] hashes = aliases
            .Where(static value => !string.IsNullOrWhiteSpace(value))
            .Take(32)
            .Select(HashAlias)
            .Distinct(StringComparer.Ordinal)
            .ToArray();
        lock (gate)
        {
            WheelDocument[] matches = hashes.Length == 0
                ? []
                : document.Wheels.Where(wheel =>
                    wheel.Model == model &&
                    wheel.VersionNumber == revision &&
                    wheel.AliasHashes.Intersect(hashes, StringComparer.Ordinal).Any()).ToArray();
            if (matches.Length > 0)
            {
                WheelDocument selected = matches.OrderBy(static wheel => wheel.ConfigurationId).First();
                if (matches.Length > 1)
                {
                    return new WheelConfigurationResolution(selected.ConfigurationId, true);
                }

                int previousCount = selected.AliasHashes.Count;
                selected.AliasHashes = selected.AliasHashes.Concat(hashes)
                    .Distinct(StringComparer.Ordinal).Take(64).ToList();
                selected.DisplayName = RequiredBounded(displayName, 128, nameof(displayName));
                if (selected.AliasHashes.Count != previousCount)
                {
                    Save();
                }

                return new WheelConfigurationResolution(selected.ConfigurationId, false);
            }

            var wheel = new WheelDocument
            {
                ConfigurationId = Guid.NewGuid(),
                Model = model,
                VersionNumber = revision,
                DisplayName = RequiredBounded(displayName, 128, nameof(displayName)),
                AliasHashes = hashes.ToList(),
                DefaultSettings = WheelTuningSettings.Default,
            };
            if (document.Wheels.Count >= MaximumWheels)
            {
                throw new InvalidOperationException("The wheel configuration limit has been reached.");
            }
            document.Wheels.Add(wheel);
            Save();
            return new WheelConfigurationResolution(wheel.ConfigurationId, false);
        }
    }

    public WheelProfileSet GetProfiles(Guid configurationId, WheelModel model, string displayName)
    {
        lock (gate)
        {
            WheelDocument wheel = GetOrCreateWheel(configurationId, model, displayName);
            return ToProfileSet(wheel);
        }
    }

    public RuntimeSettings GetDefaultRuntimeSettings(Guid configurationId, WheelModel model, string displayName)
    {
        lock (gate)
        {
            return GetOrCreateWheel(configurationId, model, displayName).DefaultSettings.ToRuntimeSettings();
        }
    }

    public WheelProfileSet SetDefault(
        Guid configurationId,
        WheelModel model,
        string displayName,
        WheelTuningSettings settings)
    {
        ValidateSettings(model, settings);
        lock (gate)
        {
            WheelDocument wheel = GetOrCreateWheel(configurationId, model, displayName);
            wheel.DefaultSettings = settings;
            Save();
            return ToProfileSet(wheel);
        }
    }

    public GameProfileInfo Upsert(UpsertProfileRequest request, WheelModel model, string wheelDisplayName)
    {
        ArgumentNullException.ThrowIfNull(request);
        string name = RequiredBounded(request.Name, 128, nameof(request.Name));
        string executablePath = NormalizeExecutablePath(request.ExecutablePath);
        string productName = Bounded(request.ProductName, 256, nameof(request.ProductName));
        string publisher = Bounded(request.Publisher, 256, nameof(request.Publisher));
        ValidateSettings(model, request.Settings);

        lock (gate)
        {
            WheelDocument wheel = GetOrCreateWheel(request.WheelConfigurationId, model, wheelDisplayName);
            ProfileEntry? existing = request.Id == Guid.Empty
                ? null
                : wheel.Profiles.FirstOrDefault(profile => profile.Id == request.Id);
            ProfileEntry? conflicting = wheel.Profiles.FirstOrDefault(profile =>
                profile.Id != request.Id &&
                string.Equals(profile.ExecutablePath, executablePath, StringComparison.OrdinalIgnoreCase));
            if (conflicting is not null)
            {
                throw new InvalidOperationException("A profile already exists for this executable.");
            }

            DateTimeOffset now = DateTimeOffset.UtcNow;
            if (existing is null)
            {
                if (wheel.Profiles.Count >= MaximumProfilesPerWheel)
                {
                    throw new InvalidOperationException("The wheel profile limit has been reached.");
                }

                existing = new ProfileEntry
                {
                    Id = request.Id == Guid.Empty ? Guid.NewGuid() : request.Id,
                    CreatedAt = now,
                };
                wheel.Profiles.Add(existing);
            }

            existing.Name = name;
            existing.ExecutablePath = executablePath;
            existing.ProductName = productName;
            existing.Publisher = publisher;
            existing.Settings = request.Settings;
            existing.UpdatedAt = now;
            Save();
            return ToProfileInfo(wheel.ConfigurationId, existing);
        }
    }

    public bool Delete(Guid configurationId, Guid profileId)
    {
        lock (gate)
        {
            WheelDocument? wheel = document.Wheels.FirstOrDefault(value => value.ConfigurationId == configurationId);
            ProfileEntry? profile = wheel?.Profiles.FirstOrDefault(value => value.Id == profileId);
            if (wheel is null || profile is null)
            {
                return false;
            }

            wheel.Profiles.Remove(profile);
            Save();
            return true;
        }
    }

    public bool RemoveWheelConfiguration(Guid configurationId)
    {
        lock (gate)
        {
            int index = document.Wheels.FindIndex(wheel => wheel.ConfigurationId == configurationId);
            if (index < 0) return false;
            WheelDocument removed = document.Wheels[index];
            document.Wheels.RemoveAt(index);
            try
            {
                Save();
            }
            catch
            {
                // A failed disk write must leave the in-memory configuration available, too.
                document.Wheels.Insert(index, removed);
                throw;
            }
            return true;
        }
    }

    public GameProfileInfo? Resolve(Guid configurationId, string? executablePath, bool markUsed = true)
    {
        if (string.IsNullOrWhiteSpace(executablePath))
        {
            return null;
        }

        string normalized;
        try
        {
            normalized = NormalizeExecutablePath(executablePath);
        }
        catch (ArgumentException)
        {
            return null;
        }

        lock (gate)
        {
            WheelDocument? wheel = document.Wheels.FirstOrDefault(value => value.ConfigurationId == configurationId);
            ProfileEntry? profile = wheel?.Profiles.FirstOrDefault(value =>
                string.Equals(value.ExecutablePath, normalized, StringComparison.OrdinalIgnoreCase));
            if (wheel is null || profile is null)
            {
                return null;
            }

            if (markUsed)
            {
                profile.LastUsedAt = DateTimeOffset.UtcNow;
                Save();
            }
            return ToProfileInfo(wheel.ConfigurationId, profile);
        }
    }

    public void MarkUsed(Guid configurationId, Guid profileId)
    {
        lock (gate)
        {
            ProfileEntry? profile = document.Wheels
                .FirstOrDefault(wheel => wheel.ConfigurationId == configurationId)?
                .Profiles.FirstOrDefault(value => value.Id == profileId);
            if (profile is null)
            {
                return;
            }

            profile.LastUsedAt = DateTimeOffset.UtcNow;
            Save();
        }
    }

    public void RecordApplication(string executablePath, string productName, string publisher)
    {
        string normalized = NormalizeExecutablePath(executablePath);
        lock (gate)
        {
            RecentApplicationEntry? existing = document.RecentApplications.FirstOrDefault(value =>
                string.Equals(value.ExecutablePath, normalized, StringComparison.OrdinalIgnoreCase));
            if (existing is null)
            {
                existing = new RecentApplicationEntry { ExecutablePath = normalized };
                document.RecentApplications.Add(existing);
            }

            existing.ProductName = Bounded(productName, 256, nameof(productName));
            existing.Publisher = Bounded(publisher, 256, nameof(publisher));
            existing.LastSeenAt = DateTimeOffset.UtcNow;
            document.RecentApplications = document.RecentApplications
                .OrderByDescending(static value => value.LastSeenAt)
                .Take(MaximumRecentApplications)
                .ToList();
            Save();
        }
    }

    public IReadOnlyList<RecentApplicationInfo> GetRecentApplications()
    {
        lock (gate)
        {
            return document.RecentApplications
                .OrderByDescending(static value => value.LastSeenAt)
                .Select(static value => new RecentApplicationInfo(
                    value.ExecutablePath,
                    value.ProductName,
                    value.Publisher,
                    value.LastSeenAt))
                .ToArray();
        }
    }

    public static string NormalizeExecutablePath(string executablePath)
    {
        ArgumentException.ThrowIfNullOrWhiteSpace(executablePath);
        string full = Path.GetFullPath(executablePath.Trim());
        if (!string.Equals(Path.GetExtension(full), ".exe", StringComparison.OrdinalIgnoreCase))
        {
            throw new ArgumentException("A profile executable must have an .exe extension.", nameof(executablePath));
        }

        return RequiredBounded(full, 1024, nameof(executablePath));
    }

    private ProfileDocument Load()
    {
        ProfileDocument? loaded = TryLoad(path) ?? TryLoad(path + ".bak");
        if (loaded is null)
        {
            return new ProfileDocument();
        }

        if (loaded.SchemaVersion != 1)
        {
            throw new InvalidDataException($"Profile schema {loaded.SchemaVersion} is not supported.");
        }

        loaded.Wheels ??= [];
        loaded.RecentApplications ??= [];
        foreach (WheelDocument wheel in loaded.Wheels)
        {
            wheel.Profiles ??= [];
            wheel.AliasHashes ??= [];
        }

        return loaded;
    }

    private static ProfileDocument? TryLoad(string candidatePath)
    {
        try
        {
            if (!File.Exists(candidatePath) || new FileInfo(candidatePath).Length > MaximumStoreBytes)
            {
                return null;
            }

            ProfileDocument? loaded = JsonSerializer.Deserialize<ProfileDocument>(File.ReadAllBytes(candidatePath), JsonOptions);
            return loaded is not null && (loaded.SchemaVersion != 1 || IsValidDocument(loaded)) ? loaded : null;
        }
        catch (Exception exception) when (exception is IOException or UnauthorizedAccessException or JsonException)
        {
            return null;
        }
    }

    private static bool IsValidDocument(ProfileDocument document)
    {
        if (document.Wheels is null || document.RecentApplications is null ||
            document.Wheels.Count > MaximumWheels ||
            document.RecentApplications.Count > MaximumRecentApplications)
        {
            return false;
        }

        foreach (WheelDocument wheel in document.Wheels)
        {
            if (wheel.ConfigurationId == Guid.Empty || !Enum.IsDefined(wheel.Model) ||
                wheel.Profiles is null || wheel.Profiles.Count > MaximumProfilesPerWheel ||
                wheel.AliasHashes is null || wheel.AliasHashes.Count > 64 ||
                wheel.AliasHashes.Any(static alias => string.IsNullOrWhiteSpace(alias) || alias.Length != 64))
            {
                return false;
            }

            try
            {
                ValidateSettings(wheel.Model, wheel.DefaultSettings);
                foreach (ProfileEntry profile in wheel.Profiles)
                {
                    _ = RequiredBounded(profile.Name, 128, nameof(profile.Name));
                    string normalized = NormalizeExecutablePath(profile.ExecutablePath);
                    if (!string.Equals(normalized, profile.ExecutablePath, StringComparison.OrdinalIgnoreCase))
                    {
                        return false;
                    }
                    _ = Bounded(profile.ProductName, 256, nameof(profile.ProductName));
                    _ = Bounded(profile.Publisher, 256, nameof(profile.Publisher));
                    ValidateSettings(wheel.Model, profile.Settings);
                }
            }
            catch (ArgumentException)
            {
                return false;
            }

            if (wheel.Profiles.Select(static profile => profile.ExecutablePath)
                .Distinct(StringComparer.OrdinalIgnoreCase).Count() != wheel.Profiles.Count)
            {
                return false;
            }
        }

        return document.RecentApplications.All(static app =>
            !string.IsNullOrWhiteSpace(app.ExecutablePath) && app.ExecutablePath.Length <= 1024 &&
            app.ProductName is not null && app.ProductName.Length <= 256 &&
            app.Publisher is not null && app.Publisher.Length <= 256);
    }

    private void Save()
    {
        string? directory = Path.GetDirectoryName(path);
        if (string.IsNullOrEmpty(directory))
        {
            throw new InvalidOperationException("The profile store requires a parent directory.");
        }

        Directory.CreateDirectory(directory);
        string temporary = path + ".tmp";
        byte[] json = JsonSerializer.SerializeToUtf8Bytes(document, JsonOptions);
        using (var stream = new FileStream(
            temporary,
            FileMode.Create,
            FileAccess.Write,
            FileShare.None,
            4096,
            FileOptions.WriteThrough))
        {
            stream.Write(json);
            stream.Flush(flushToDisk: true);
        }

        if (File.Exists(path))
        {
            File.Replace(temporary, path, path + ".bak", ignoreMetadataErrors: true);
        }
        else
        {
            File.Move(temporary, path);
        }
    }

    private WheelDocument GetOrCreateWheel(Guid configurationId, WheelModel model, string displayName)
    {
        if (configurationId == Guid.Empty)
        {
            throw new ArgumentException("A wheel configuration identifier is required.", nameof(configurationId));
        }

        WheelDocument? wheel = document.Wheels.FirstOrDefault(value => value.ConfigurationId == configurationId);
        if (wheel is null)
        {
            wheel = new WheelDocument
            {
                ConfigurationId = configurationId,
                Model = model,
                DisplayName = RequiredBounded(displayName, 128, nameof(displayName)),
                DefaultSettings = WheelTuningSettings.Default,
            };
            if (document.Wheels.Count >= MaximumWheels)
            {
                throw new InvalidOperationException("The wheel configuration limit has been reached.");
            }
            document.Wheels.Add(wheel);
        }
        else
        {
            wheel.Model = model;
            wheel.DisplayName = RequiredBounded(displayName, 128, nameof(displayName));
        }

        return wheel;
    }

    private static void ValidateSettings(WheelModel model, WheelTuningSettings settings)
    {
        WheelDefinition definition = ClassicWheelCatalog.GetDefinition(model);
        if (!settings.TryValidate(definition, out string error))
        {
            throw new ArgumentOutOfRangeException(nameof(settings), error);
        }
    }

    private static WheelProfileSet ToProfileSet(WheelDocument wheel) => new(
        wheel.ConfigurationId,
        wheel.Model,
        wheel.DisplayName,
        wheel.DefaultSettings,
        wheel.Profiles.OrderBy(static value => value.Name, StringComparer.OrdinalIgnoreCase)
            .Select(value => ToProfileInfo(wheel.ConfigurationId, value)).ToArray());

    private static GameProfileInfo ToProfileInfo(Guid wheelId, ProfileEntry profile) => new(
        profile.Id,
        wheelId,
        profile.Name,
        profile.ExecutablePath,
        profile.ProductName,
        profile.Publisher,
        profile.Settings,
        profile.CreatedAt,
        profile.UpdatedAt,
        profile.LastUsedAt);

    private static string RequiredBounded(string value, int maximum, string parameterName)
    {
        ArgumentException.ThrowIfNullOrWhiteSpace(value, parameterName);
        return Bounded(value.Trim(), maximum, parameterName);
    }

    private static string Bounded(string? value, int maximum, string parameterName)
    {
        string result = value?.Trim() ?? string.Empty;
        if (result.Length > maximum)
        {
            throw new ArgumentOutOfRangeException(parameterName, $"Text cannot exceed {maximum} characters.");
        }

        return result;
    }

    private static string HashAlias(string alias) =>
        Convert.ToHexString(SHA256.HashData(Encoding.UTF8.GetBytes(alias.Trim().ToUpperInvariant())));

    private sealed class ProfileDocument
    {
        public int SchemaVersion { get; set; } = 1;
        public List<WheelDocument> Wheels { get; set; } = [];
        public List<RecentApplicationEntry> RecentApplications { get; set; } = [];
    }

    private sealed class WheelDocument
    {
        public Guid ConfigurationId { get; set; }
        public WheelModel Model { get; set; }
        public ushort VersionNumber { get; set; }
        public string DisplayName { get; set; } = string.Empty;
        public List<string> AliasHashes { get; set; } = [];
        public WheelTuningSettings DefaultSettings { get; set; } = WheelTuningSettings.Default;
        public List<ProfileEntry> Profiles { get; set; } = [];
    }

    private sealed class ProfileEntry
    {
        public Guid Id { get; set; }
        public string Name { get; set; } = string.Empty;
        public string ExecutablePath { get; set; } = string.Empty;
        public string ProductName { get; set; } = string.Empty;
        public string Publisher { get; set; } = string.Empty;
        public WheelTuningSettings Settings { get; set; } = WheelTuningSettings.Default;
        public DateTimeOffset CreatedAt { get; set; }
        public DateTimeOffset UpdatedAt { get; set; }
        public DateTimeOffset? LastUsedAt { get; set; }
    }

    private sealed class RecentApplicationEntry
    {
        public string ExecutablePath { get; set; } = string.Empty;
        public string ProductName { get; set; } = string.Empty;
        public string Publisher { get; set; } = string.Empty;
        public DateTimeOffset LastSeenAt { get; set; }
    }
}

public readonly record struct WheelConfigurationResolution(Guid ConfigurationId, bool IsAmbiguous);
