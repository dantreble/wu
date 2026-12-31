#pragma once

#include "CoreMinimal.h"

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
	FDelegateHandle Ticker;

	bool Tick(float DeltaTime);

	static void Open(const FString& AssetPath, const FString& NodePath);
	static FString Directory();
	/** Tells `wu-unreal` that this project is open, and in which process. */
	static FString ProcessIdFile();
};
