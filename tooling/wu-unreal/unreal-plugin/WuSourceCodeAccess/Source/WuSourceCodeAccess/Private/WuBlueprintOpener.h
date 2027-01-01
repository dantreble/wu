#pragma once

#include "Containers/Ticker.h"
#include "CoreMinimal.h"
#include "Misc/EngineVersionComparison.h"

/**
 * Opens the Blueprints that are picked in Wu's search results. `wu-unreal`
 * leaves a file per request in Saved/Wu/Open: the asset's path on the first
 * line and, if there is one, the graph node's path on the second.
 */
class FWuBlueprintOpener
{
public:
	void Startup();
	void Shutdown();

private:
#if UE_VERSION_OLDER_THAN(5, 0, 0)
	FDelegateHandle Ticker;
#else
	FTSTicker::FDelegateHandle Ticker;
#endif
	bool bStarted = false;

	bool Tick(float DeltaTime);

	static void Open(const FString& AssetPath, const FString& NodePath);
	static FString Directory();
	/** Tells `wu-unreal` that this project is open, and in which process. */
	static FString ProcessIdFile();
};
